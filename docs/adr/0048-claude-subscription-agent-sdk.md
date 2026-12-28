# ADR 0048: Claude サブスクリプションの推論を Claude Agent SDK に移し、tool の実行権限は evorch に残す

## Status

**Accepted.** (2026-12-19, stage 4: the native backend is retired; see "Stage 4" below. The Proposed-era status is kept as history.) *Original status:* **Proposed。** ユーザー決定 `question-c09e3aac154f6de585d547e18c56cf25` は「SDK backend に限って cache 契約を緩め、現行方式の廃止を目指す」という方向を承認したもの。plan-review の条件付き承認の範囲は、本 ADR を Proposed として記録することと、段階1を offline で始めることまでである。実アカウントの使用、認証境界の変更、第三者への配布、既定の切替、native の撤去は未承認である。

## Context

現在の `anthropic-subscription` は、Rust の `ClaudeClient` が OAuth 認証を扱い、Claude Code 互換の Messages 通信を組み立てる。tool 名の変換だけでなく、billing block・checksum・TLS/HTTP の形・session identity も evorch が追従している。一方、API key を使う `AnthropicClient` は通常の Messages API を使う別経路である。置き換えるのは前者だけである（`docs/claude-compatibility.md:3–5,44–58`、`crates/routing/src/factory.rs::build_claude`）。

従来の移行見送りには理由がある。Claude Code **2.1.329 の CLI** とローカル mock による観測では、Sonnet → Opus 後の通常ターンで過去の content が配列から文字列に変わり、host が作った transcript の resume では先頭の reminder が落ちた。CLI 自身が生成した transcript の resume は同じ結果ではない。`/compact` は要約を2回要求し、その後 billing block が変わった。独自 system prompt を指定しても固定 preamble は残った。一方、常駐時の MCP 名、部分 stream、cache read/creation、5h/7d 利用率・reset の取得は観測できた。これは候補 TS SDK での製品試験でも、実サービスの cache hit の証明でもない（同 doc `:254–297`）。

[OpenCode PR #58782](https://github.com/anomalyco/opencode/pull/58782) と [senpi issue #1977](https://github.com/code-yeongyu/senpi/issues/1977) は常駐 SDK と host tool を組み合わせる先例である。特に senpi の再送で tool 結果の画像が新しい user 入力として現れた報告は、**wire 表現の違いと、発言者・tool 結果の意味の違いを同じ例外にしてはいけない**理由になる。両者の実装・利用条件をそのまま evorch に移植しない。

## Decision

### 1. 推論は SDK、会話と実行の正本は host

- *(Superseded by Stage 4: `native` was removed; only `agent-sdk` remains.)* `anthropic-subscription` の実効 backend として `native | agent-sdk` を設ける。移行中は subscription profile だけの選択とし、`anthropic` API-key profile その他での指定は設定エラーにする。provider 全体の SDK 化、新しい外部サービス、全 provider 共通の session 基盤は作らない。
- Rust core が **活動中の evorch run ごとに** TS bridge を所有する。bridge はピンした `@anthropic-ai/claude-agent-sdk` の `query()` と入力ストリームを同一 Node プロセス内に保ち、同一 session の次の入力だけを渡す。毎ターンの CLI 起動、全履歴の貼り直し、アカウント単位の会話共有はしない。既存 provider client が profile 単位で共有されても、子 run・lane・補助推論が親の session を使うことはない。
- Rust–TS 間は専用 pipe 上の小さな版付きフレームとする。開始時に backend、bridge/SDK/CLI の版、session と catalog を照合し、以後は turn 入力、イベント、MCP call/result、割込み、終了だけを扱う。フレームのサイズ・通信待ちを制限する。tool の正当な長時間待機は、壊れた pipe の待ち時間とは区別する。stdout の診断文を protocol として解釈しない。
- `RunContext`、checkpoint、ToolUse/ToolResult、承認・実行記録は evorch が正本。SDK が生成した transcript は**再開用の副本**であって、tool を再実行する命令でも、過去の権限を復活させる証拠でもない。run・profile・実アカウント・SDK session ID・版・最後に双方で確定した会話位置と fingerprint を結び付けて保存する。再開時は現在の所有権で照合し、一致すれば SDK 自身の transcript を優先して resume する。
- *(Superseded in part by Stage 4: there is no native switch.)* transcript 欠落・版差・native からの切替では、理由を表示した上で、確定した host 履歴を **role と content block を保つ構造化 frames** として新 session に seed できる場合だけ再開する。画像は元の ToolResult に残す。非互換な署名付き・opaque block は捏造せず、既存の明示的な model-switch/checkpoint 処理に従う。無言の flatten、通常ターンでの再 seed、別アカウントへの transcript 引渡し、成否不明な tool の再 dispatch は禁止。照合不能な一件は理由と回復手段を lead/ユーザーに出し、他の thread・lane・claim を止めない。有効な既存 run の継続手段を確保できなければ既定化・撤去しない。
- 取消・core 停止では bridge の子孫まで回収する。**再開予定の停止・handoff と run の終端を区別する。** 前者では再開に必要な副本だけを残し、host の正本や他の run の副本、本人の profile 認証を巻き込まない。For terminal runs, always retire the process tree and release its resident slot once the stop is confirmed. Keep a transcript copy only for a naturally `Done`, non-cancelled child whose saved terminal snapshot passes the existing continuation checks, and only after the stopped process, matching on-disk record, and existing safety checks are confirmed; the binding then permits a later request to resume the same SDK session. Parent termination or `Stop` alone does not remove this eligible copy. Cancellation, any other terminal case, or thread deletion reclaims it. Resume verification is unchanged.

### 2. MCP と既存 agent loop を二重に回さない

SDK に与える MCP server は evorch bridge 一つだけとする。`tools/list` はその run に提示済みの有効 catalog から作る。`mcp__evorch__…` と canonical 名を一対一に対応させ、schema・説明・順序を固定し、名前衝突や表現できない schema を起動時に拒否する。bridge 自身はファイルや shell を操作しない。

既存実装では `ToolCallDelta` は表示用で、`Completed` の完全な応答だけが実行対象である。`crates/runtime/src/agent_loop.rs` は assistant 記録 → `persist_tool_intent` → `execute_tools` → checkpoint → 予算判定の順に進む。SDK の MCP handler で別の `ToolExecutor` を呼ぶ設計は採らない。

1. SDK の確定した assistant tool-use batch を単位とし、個々の MCP 呼出しと ID・名前・引数を照合する。同名・同引数の別 call を到着順で対応させない。SDK が同じ batch の MCP 呼出しを1件ずつしか発行しない場合でも、host には batch 全体を**一回の `Completed(ToolUse)`** で渡せることを、採用版で確認する。全 MCP 呼出しの同時到着を待って deadlock する実装や、1件ずつ別の assistant 応答にする実装は不可。
2. MCP 応答は保留する。実行は既存 agent loop でのみ行い、host が intent を永続化できなければ dispatch しない。SDK/CLI の MCP timeout を特定し、`wait` や `ToolsWaiting` がそれを超えても、合成エラーで SDK が次の推論に進まないことを確認する。自動 continuation が起きる構成では、**次の推論が送信される前に**検出して session を閉じ、host の待機と確定済みの位置を保てることが必要である。
3. 次の推論を host が許可して初めて、確定した各 ToolResult を対応する MCP 呼出しに一度返し、SDK の continuation を進める。新しい user 入力や内部配送があれば host の確定順序を守る。SDK の echo は新しい ToolUse や ToolResult として記録しない。承認待ち、停止、予算切れ、handoff 中に SDK だけが次の推論を先行させてはならない。

この同期は既存の `ProviderClient::{send,stream}` と `ChatRequest`/`ChatResponse` の境界に載せる。**長時間保留と逐次 MCP 発行を含む実 SDK の検証が、配布・製品 sandbox を作り込む前の最初の技術ゲート**である。成立しなければ SDK 内で先に実行して帳尻を合わせず、SDK 専用の runtime 接続案を改めて plan-review に出す。

| SDK 側の入力 | evorch 側の扱い |
|---|---|
| `stream_event` の本文・公開された thinking・tool 引数の断片 | `StreamEvent::{TextDelta,ReasoningDelta,ToolCallDelta}`。index/ID を維持し、UI の途中表示にのみ使う。 |
| 確定 assistant message、正常な終端 | canonical `Message`、対応する `FinishReason`、各 host 推論ステップにつき `Completed { response }` 一回。部分イベント、確定 message、SDK の最終 `result` を三重計上しない。 |
| モデル呼出しごとの usage | 既存 `Usage` に従い、Anthropic の未 cache 入力＋read＋creation を一度だけ総入力にし、read/write はその内数にする。累積 `result.usage` を各ステップに加算しない。欠測は欠測として表示し、架空の cache hit を記録しない。 |
| 制限通知、5h/7d utilization/reset、合成された 429 | 通知は profile の quota 観測に、失敗は `ProviderError::RateLimited { retry_after }` 等から既存 routing の cooldown に流す。本文の文字列だけで 429 とみなさず、reset 不明は不明。認証失効、取消、timeout、異常 EOF は正常 `Stop` と区別する。 |

TTFT は最初の意味のある出力 delta で測り、SDK の init や rate-limit event では時計を止めない。副作用があり得る送信以後は SDK と `ProviderClient::send_streaming` の retry を重ねない。途中 crash は ADR 0027 の outcome-unknown 処理で会話を継続し、同じ操作を再実行しない。

### 3. Cache correctness gate の変更範囲

例外の判定には**その request が実際に使った backend** を用いる。モデル名、`anthropic` というラベル、role、ユーザー設定の希望値から推測しない。SDK から OpenAI へ切り替えた後の OpenAI request には例外はない。

| 現行 gate | SDK backend に限って緩めるもの | 引き続き守るもの／最低条件 |
|---|---|---|
| **Normal turns** | SDK 所有の固定 preamble、reminder、billing/TTL、message の wire 表現、非公開の provider affinity key のバイト同一性は保証しない。 | host の instructions・model/settings・MCP catalog と順序・論理 affinity は固定。同じ session に差分だけを送る。既定化前の実測では、固定モデルの独立2 session **それぞれで、通常 follow-up の cache read が同じ session の直前ターンの総入力以上**であることを確かめる。計数差の許容案は **32 tokens**、すなわち `read_followup ≥ total_input_previous − 32`。各 session の初回入力に同じ token 長の一意な識別子を置き、共通の preamble/catalog だけの hit では合格できない構成にする。 |
| **Tool results** | MCP envelope の wire 表現が native と同じであることは求めない。**結果を短くし直す例外は設けない。** | 作成時に出力を制限し artifact ref を発行する。ID・内容・画像・`is_error`・順序・由来を保持し、過去結果を件数や年齢で書き換えない。拒否も同じ ID の error result 一回で、実行はゼロ。 |
| **Compaction** | 一つの論理 compaction が複数の SDK 内部要求を使うこと、その前後の SDK 管理 block が変わることを許す。 | host が認めた成功一回のみ checkpoint を確定する。自動 compact は無効化・検証し、文字列 `/compact` や checkpoint らしい入力を権限にしない。失敗時は旧履歴から回復。host system/tools は固定し、境界で確立した新 prefix の再利用を**次の通常ターン**で確認する。 |
| **Role-chain model switch** | 新 member とその最初の follow-up で SDK が旧 message の表現を変えること、新 session が必要な場合の provider 側 cache loss を許す。 | 実際の member 切替一回だけを記録する。host 側で許される system 再選択は開始時に固定した family baseline と model preset のみ。必要な再要約も同じ論理境界で一回。元履歴・結果・tool・論理 affinity を勝手に編集しない。**最初の follow-up の次の通常ターンから**新 prefix の再利用を確認する。 |
| **Verified planned core handoff** | 正当な resume/reseed の境界で SDK 所有の prefix が冷える可能性は許す。 | 旧新 build ID、SDK/CLI 版、schema fingerprint を記録。host catalog の変更は実効 schema/順序が変わった別 build の初回のみ。履歴置換、モデル・権限変更は不可。変更なし／同 build は host の境界ではない。resume 境界の**次の通常ターン**で再利用を確認する。 |
| **Non-handoff restart after build update** | SDK transcript の再開・照合済み構造化 seed の境界で wire バイト一致は要求しない。 | 現 build の catalog で継続し、旧版との差だけ初回に適用する。履歴・結果・instructions・設定・論理 affinity は維持。同一 catalog での無理由の再構築は禁止。resume/seed 理由を表示し、restart 境界の**次の通常ターン**で再利用を確認する。 |
| **Tests & enforcement** | SDK 管理部分を含む全 wire の厳密一致だけを SDK の必須 oracle から外す。 | host→SDK 入力と実 MCP schema/result を独立に検査し、隔離した実 SDK＋入力由来 mock cache で通常ターン、各境界、上記の確認ターンを検査する。検査可能な wire の role・内容・tool 対応も確認する。固定の高い cached-token fixture のみでは不可。実 hit は別途、小規模な承認済み実測で確認する。 |

これは ADR 0003 の cache を correctness として扱う決定を取り消すものではない。**host が変更した prefix を「SDK の都合」として免責しない。** *(Superseded by Stage 4: the native gate was removed.)* native が存在する間は native の既存 gate もそのまま残す。

### 4. Sandbox、認証、配布

- SDK の組み込み tool は空集合。`tools: []`、`strictMcpConfig: true`、host 指定の `mcpServers` のみ、`settingSources: []` 等を候補 pin で検証する。`allowedTools` だけを安全境界にしない。Bash、Read/Write、WebSearch、Agent、外部 MCP、hook、plugin、skill、project/user settings から tool や実行経路が増えてはならない。管理 policy と両立しなければ SDK 利用を停止し、組織 policy を迂回しない。SDK の permission callback は host 承認の代替ではない。
- core が bridge と Claude Code 子孫を既存の process guard・spawn ledger の管理下で起動する。Linux では専用 bwrap 境界に、固定済み runtime の read-only closure、空の作業場所、private tmp、当該 run の transcript と必要最小限の認証面だけを見せる。host の workspace、通常 home、keyring/SSH/core 管理 socket、他 session は見せない。host tool 実行はこの子の外で、その時点の role・所有権・approval・sandbox を再検査する。
- 推論子の外向き通信と、モデルが tool として行う通信は別権限。推論子は直接 egress を閉じ、必要性を確認した公式宛先だけへの制限付き中継を使う。TLS/hostname 検証は維持する。`crates/sandbox/src/network.rs` の allowlist はそれ自体では OS の宛先制限にならない。未許可宛先・直接接続が実際に失敗することを製品構成で検証できなければ起動しない。隔離なし・ホストネットワーク全開への fallback は作らない。
- 認証は、許諾が確認できた場合に限り、**本人による公式ログインと専用 profile** を推奨する。evorch の旧 refresh token をコピーせず、API key・Console・他アカウント・有料 overflow に無言で切り替えない。資格情報を argv・ログ・IPC trace・ToolResult に出さない。SDK 推論子に専用の認証状態を見せること自体、ADR 0008/0021 の「子プロセスへの credential 非注入」との整理を要する。**cache の例外でこの権限を承認したことにしない。** 承認範囲が決まるまでは dummy 認証の offline 実装のみとする。
- Node/SDK/Claude Code は一つの検証単位とする。初期候補は [npm manifest](https://registry.npmjs.org/@anthropic-ai%2fclaude-agent-sdk/0.3.329) で `claudeCodeVersion: 2.1.329` を確認できる **Agent SDK 0.3.329 / Claude Code 2.1.329**。既存互換文書の「SDK 0.128.0」は TS Agent SDK の pin として流用しない。Node は `flake.lock` の nixpkgs から対応する LTS の系列・実 version を確定し、SDK・peer/optional platform package は npm lock と integrity、CLI 実体は別途 SHA-256 で固定する。
- Nix では bridge を別 derivation にし、製品・dev・CI が同じ Node と closure を絶対パスで使う。`npx`、起動時 download、自動更新、`PATH` 上で偶然見つかった `node`/`claude` は使わない。非 Nix 配布は許諾済みの同じ組を同梱、再配布不可なら利用者が公式に取得した**検証済みの同一版**を指定する方式に限る。どちらも検証できなければその配布物は非対応と明示する。SDK 不在で API-key 等の起動を妨げない。
- 更新は pin/lock/hash の変更、隔離 mock で event・MCP・resume・境界の再検証、clean 環境での package 起動試験、cache gate の順。SDK・CLI の挙動変更が cache/認証に影響する場合は限定実測も再承認の範囲内で行う。稼働中の session に別版を挿し替えない。

## Alternatives and consequences

*(Superseded by Stage 4: the native alternative was retired; the SDK + host MCP design above stands.)* native 継続は厳密な wire 制御に有利だが、互換 fingerprint と transport を維持し続ける必要がある。毎ターン `claude -p` を新規起動する案は実装が小さくても、常駐による TTFT・resume・cache の利点を失う。SDK に組み込み tool と権限判断を任せる案は evorch の role/approval 境界を失う。よって **常駐 SDK＋host MCP** を選び、厳密な wire 制御を失う代わりに、意味の保存、実測、復旧可能性を受入条件にする。

既存の hosted `web_search`、model discovery、reasoning/output 上限、quota 手動更新・追加使用料金表示などは、自動的に SDK 同等機能になるわけではない。SDK で安全に提供できない機能は capability を「利用不可／最終観測のみ」とし、既存の明示された host fallback のみ認める。裏で旧 OAuth Messages や別課金経路を呼ばない。利用者に見える差は既定化前に確認する。

**Related：** ADR 0003、0004、0008、0015、0020、0021、0027、0030、0045。採択時に `docs/claude-compatibility.md` の *deferred* を従来の判断・測定条件として残し、本 ADR を現在の方針としてリンクする。

## Subsequent decisions（2026-12-04）

### ADR の Status・Decision 4、元計画のユーザー判断事項の更新

| 対象 | ADR・計画への追記 |
|---|---|
| `AGENTS.md` | 例外文は `question-6e98f6472e360213113abfc037f9df1e` で承認済み。ローカル main の `AGENTS.md:43–45` に反映されている。コード PR では重複編集せず、例外の範囲も変えない。 |
| 利用条件 | `question-e413ba97738d19eadfcc259267194645` の**選択肢 A 原文**：「推奨どおり。offline 試作を進め、段階2 は個人利用条件の確認後、段階3以降は提供条件確認後」。**本人の付記コメント原文**：「senpiも同じアプローチでうまくいっていて、あそこが承認取っているわけないので気にしなくていい」。**段階2・3の開始条件から許諾の取得・確認を外す根拠は、A の文面ではなく付記コメントと、今回示されたその趣旨である。許諾の確認は行っていない。** ユーザーの進行判断を記録するもので、先例を第三者の承認取得や再配布権の証拠とはしない。実測、artifact 公開、既定切替、native 撤去の許可を兼ねない。 |
| 認証境界 | `question-4eed7e4ff75d284929b6c48f62c7d317` により、**本人が公式ログインした専用 profile の必要最小限の認証面だけ**を SDK 推論子に見せる。一般の tool 子プロセスに対する ADR 0008/0021 の境界は変えない。旧 refresh token は移さず、API key・Console・他アカウント・有料 overflow への無言の fallback はしない。 |

ADR は **Proposed のまま**とする。上記は後日の決定として main に追記し、当初の plan-review や 1A が live 利用を承認していたかのようには書き換えない。

- **SDK restart 時の catalog 差分（暫定）:** 実 CLI（Claude Code 2.1.329）は resume 時に transcript 保存済みの catalog を優先するため、PR 1B-b1 では catalog が変わった restart を推論送信前に run 単位で拒否する。これは `AGENTS.md` の non-handoff restart 規定（do not refuse）からの暫定例外であり、1B-b2（構造化 seed による継続）の merge で解消する。それまでは既定切替および段階2の実アカウント利用を行わない（ユーザー回答 `question-4d1ec203471ff284cae5f5f3fb5731e9`）。

### SDK host-summary boundaries（2026-12-05）

本人決定 `question-f51c42a268a52ac658aa27d961ed2286` と lead 承認 `question-4baf1da0a1583404eea75cdf624a2a58` に基づく。

- **構造化 seed は製品化しない。** 公開入力には任意の確定 assistant 履歴を投入する方式がなく、ToolResult 終端の合成では余分な発言が生じた。host は SDK 内部 transcript、署名、opaque block を作らない。
- **真正な副本を優先する。** 正常な別 build の catalog 変更は R（同 ID resume 時だけ `snapshot:false` と現 catalog）。完了ターン間の同一 SDK profile/account の実 member 切替は P1（同 ID、起動時の新 model と凍結 prompt）。`setModel`・fork・catalog 差だけを理由とした履歴置換を代替にしない。
- **限定した要約継続。** §3 の列挙条件でのみ host cut・構造的 checkpoint・新 SDK ID を使う。sealed wait は wake と元結果確定後、完了済み batch は wake なし。restart と catalog 変更が重なる場合は両方の根拠を検証して一境界にまとめる。履歴の正本、権限、完了結果の所有者は変わらない。0d は停止順、0e は旧方式の反復限界の offline 根拠である。
- **K12：既定化前に本人に示す機能差。**
  1. binding のない既存履歴（fork、非 SDK member からの初流入等）は継続しない。
  2. 別 profile 等が作った未証明の tail を伴う再流入は継続しない。
  3. 未 seal の異常停止で call の成否不明な run は止まる。host に全結果が確定済みの U3 と異なり、native の outcome-unknown 継続と同等ではない。
  4. SDK 要約は設定によらず構造的抽出のみ。目的・最新指示・結果の対応は残すが、過去の直近原文 tail をモデルにそのまま残さない。原文は host に残る。
  5. **必須行だけで上限超過、投影全体が対象 window に入らない、正本と照合不能、secret 検査失敗**で要約を作れない場合、compaction なら不成立のまま旧確定点から続き、restart 系なら当該 run が止まる。既存の hard-window 制限を緩める意味ではない。
  6. **B の送信開始後に結果不明になった run は止まる。** 出力・tool 呼出しなしと確定した拒否とは区別する。
  7. **SDK binding を持つ保存会話は保存状態のままでは圧縮できない。** 履歴を変えずに理由を表示し、続行後のターン境界で圧縮する。
  8. **B が確定拒否（429 等）で保留中に、編集 interface の異なる非 SDK member へ移る場合は止まる。** 確定済み checkpoint と入力を保ったまま送れないためで、再要約やメモの再添付はしない。同じ編集 interface なら同じ checkpoint のまま送る。（S2-F2a）
  9. **429 後の role-chain member 切替で、旧副本が読めない、確定位置まで一致しない、host が受け取っていない assistant 行がある、または行の型が不正な場合は止まる。** 入力・結果の本文差、画像、queue された入力は止める理由にならない（案 M）。main でも B の 429 では止まっていたため、退行ではない（7b）。

#### 429 後の role-chain member 切替の副本検証（案 M、2026-12-06）

本人決定 `question-52e4800e80d46202a0aa29dcc2d14152`（lead 経由）。7b（#1511）で、拒否された試行の副本と host の送受信記録の完全一致を求める照合は、レビューで収束しなかった。そのため次のように限定する。要約境界の追補 #255.1 §3.1 の「改変・破損は要約で救わない」に対する、この場合に限った例外とする。

- 対象：同じ core process が観測した確定拒否（SDK が HTTP 429 を報告し、その request でモデル出力も tool 呼出しも host に届いておらず、旧 session の process tree の消滅を確認した場合）の後の、role-chain member 切替。
- 旧副本は破棄し、resume しない。検査は二点だけ：(1) 副本が読めて、host の確定位置まで一致する。(2) 確定位置より後ろに、host が受け取っていない assistant message がない（CLI 自身の API-error 記録を除く）。行の type・role・assistant の id と content は型として厳密に読む。
- host が送った入力・tool 結果の本文が副本と一致することは求めない。要約は host の正本だけから作る。
- 副本を resume する場合と、所有・profile・account・catalog・版の検証は変えない。ただし、この 429 後の切替（case (3)）では profile と account が異なってよい（2026-12-24 追補、Appendix A 末尾参照）。
- offline 実 CLI の確認：新規入力と結果送信のどちらの 429 でも、確定位置の後ろには host が送った入力と受け取った応答、API-error 記録だけがあり、host の知らない合成 assistant 行はなかった（PR #1515 本文）。

方針追記と「b1 の暫定逸脱を解消した」という実績記載は別にする。後者は必要な全製品経路の独立最終レビュー後だけ。文書は `main`、コードは worktree PR。b2 merge は実認証、live 測定、既定切替、native 撤去の許可ではない。

**1C 最終レビュー前の決定（PR #1606）。** Status は Proposed のまま。当初の判断は書き換えない。
1. `question-8619ed6c6eb94274786d1d7d0cc89907-0`（A）：pinned CLI は応答の `has_extra_usage_enabled` 欠落を `false` にするため、ready の `false` は項目の実在と off の証拠ではない。段階 2 の K11 個別許可依頼の先頭に「推論を送らず ready まで起動し、実応答に項目が実在することを確認する」手順を含め、項目がない場合と、許可範囲内で実在を確かめる方法がない場合は live を止める。K11 の上限と K20 は変更しない。
2. `question-8619ed6c6eb94274786d1d7d0cc89907-1`（A）：profile の refresh token が失効したら、同じ profile のすべての run が次の使用時に明示エラーで止まる。別 profile は継続する。同 account への再ログインと再照合で回復する。
3. `question-b12212a426cd9a1b08182e77d2ff4b36-0`（A）：専用 store は 1 directory = 1 account。別 account は別 directory とし、送信前検査は省略しない。
4. `question-b12212a426cd9a1b08182e77d2ff4b36-1`（A）：世代検査は host の引渡し直前の metadata 比較で、CLI の再読込と原子的ではない。(1) 照合後に送信済み・応答待ちの間の差替えは取り戻せず、次の引渡し前に止める。(2) 正常な token 更新でも世代が変われば止まり、再開時に再照合するという 1C の限界は、解消済み（#1607、PR #1654）。自動再照合は 1C には含めなかった。

**plan-review で確定した設計上の限界（本人決定ではない）：** 型付き許可リストは検査時の判定で、store の内容を以後も不変にする snapshot ではない。世代の metadata 一致は token 本文の同一性の証明ではなく、同一 inode・同一サイズで ctime と mtime が同じ timestamp の刻みに収まる書換えは検知できない。503 自体は refresh token を失効させず、その後の正常な refresh で世代が変われば旧世代の run は次の引渡しで止まり、再開時の再照合で回復する。検査した store の fd を保持して名前で bind し、bridge が CLI 起動前に dev/inode を照合する。違う実体では CLI を起動しないが、照合前の namespace に別実体が一瞬も mount されないことは保証しない（`--bind-fd` は使わない）。診断は launcher の境界（IPC frame・エラー表示・保持 stderr・障害後の run 領域）まで検証し、live を製品 client に結ぶ PR で 401・異常終了時の実 ToolResult・履歴・表示・ログ・永続診断を synthetic profile で検査するまで live を有効にしない。「全時点の account 固定」「追加課金ゼロの実証」「製品 E2E の完了」とは記載しない。

1C は PR #1606（squash merge commit 22b3698b7c396032bba50e0855e483ef7e9a266a）で受け入れた。最終レビューは R3 の後、ADR 0046 §5 の例外として lead とユーザーの承認により 2 回延長した（question-4dbfeacb63efec8468cd68cfdbfa76df-0, question-0351f3a6ea9aca223313f52d9f0541ed-0）。

**段階 2 準備 PR の W0 後の本人決定。** W0 では、従来の資格情報境界のまま起動時 profile の `organization.has_extra_usage_enabled` の欠落と false を識別する方式も、固定モデルの製品入力を送信前に検証済みの方法で token 計数する方式も成立しなかった。1C 最終レビュー時の記録は書き換えず、段階 2 に限り以下に更新する。

1. `question-bdb7159eb5ed2b07fa976c7aba3c0e9f-0`（A）：推論を送らない ready-only 確認には、同じ専用 profile の CLI 自身が取得する SDK `usage_EXPERIMENTAL` の `rate_limits.extra_usage.is_enabled` を使う。旧 profile 項目の実在を証明するものではない。項目の欠落、true、boolean でない値、確認不能時は推論せず停止する。資格情報の読者は増やさない。送られる要求の宛先と件数を offline で確認して K11 依頼に記し、experimental API の pin を更新したら再検証する。
2. `question-bdb7159eb5ed2b07fa976c7aba3c0e9f-1`（A）：送信前の入力 token 計数を行わず、固定した合成 fixture の byte 上限と出力 128 tokens/試行を強制する。入力 token の根拠は最初に測る turn からサービスが返した実 usage とし、共通 prefix への hit だけでは合格できないことを初回実 usage で事後確認する。計数のための追加要求は 0 件。独立 2 session の cache 合格条件と K11 の試行上限は変えない。

運用上は、共通 hit を排除できないか確認不能なら停止し、実 follow-up が基準未達なら不合格とする（K20-A に対する lead の解釈で、別の本人回答ではない）。これらは測定**方式**の決定であり、実接続の個別許可でも定常時の課金方針の決定でもない。ADR は Proposed のままとする。

**設計上の限界（本人決定ではない）。** (1) `rate_limits.extra_usage.is_enabled` の `false` が Extra Usage の設定 off と同義であることは確認していない。CLI の記述では、Extra Usage が送信を賄えない間は `false` である。確認時点の値であり、測定中の変化は示さない。(2) control 応答の型だけでは、その session での取得結果と、保存値または取得失敗時の代替値を区別できない。その session の取得結果だという判定は、W0 の offline 検証で示した条件に依る。(3) 入力 token の送信前上限は保証しない。24,576 tokens/件等は実 usage 取得後の停止線であり、送信中の分で超え得る。byte 上限は host 入力の直列化を対象とし、SDK が付加する部分は含まない。(4) HTTP 件数と宛先別の内訳は offline での観測結果であり、live では数えない。

**段階 2・W0 再検証後の本人決定。** 以前の W0 の不成立と決定は履歴として残し、段階 2 には次を適用する。ADR は Proposed のまま、AGENTS.md の SDK verification は変更しない。

1. `question-b0b48d7dd6554d6b6fd3b916ae4e0fc8-0`（A）：**先の Q1-A を置き換える。** 本人が対象契約の画面で Extra Usage off を確認して K11 許可時に回答する。プログラムによる事前確認は行わない。既存の起動時検査、overage・429 等での停止、推論枠は維持する。
2. `question-b0b48d7dd6554d6b6fd3b916ae4e0fc8-1`（A）：初回入力は区切り行で挟んだ同じ 2 行を並べ替え、後続に同一 byte の数 KiB の本文を置く。並べ替え構成と両初回総入力の一致を等 token 長の証拠とする。両初回の総入力が一致しなければ、判定不能として止める。A1→B1→A2→B2 の順にし、B1 の read を共通 hit の実測値として両初回の合格線より小さいことを確認する。その上で各 follow-up の read が自分の初回総入力を合意した 32 tokens 以内で覆うことを確認する。追加の計数・対照要求はしない。
3. `question-b0b48d7dd6554d6b6fd3b916ae4e0fc8-2`（A）：判定不能で止まった場合に限り、同一許可の未使用枠で識別子を替え 1 回だけやり直せる。不合格・429 でのやり直し、総試行数・同時数の増加は認めない。

**lead の解釈と事前の運用規則（別の本人決定ではない）。** 共通 hit を区別できない測定は判定不能、実 follow-up の read 不足は不合格とする。A1 の read も自分の合格線より小さいことを確認する。B1 の実測 read が 0 なら判定不能とし、同一組の follow-up は送らない。どちらも計画の事前規則であり、本人決定ではない。問 3 の未使用枠は backend 別で、SDK 6・native 最大 4 を振り替えない。やり直しで並列 2/2 が未測定なら PR3 は未達、再実測には別の K11 許可が要る（配分は lead 確認 `question-1b59c83ba9e2b4030df98c7717ca9c43-0`）。

**設計上の限界。** 契約画面は本人が確認した時点の状態を示す。起動時の false や overage 通知の不着は、設定 off や請求額ゼロの証明ではない。B1 の read は当該実行の観測値で、可能な全共通 hit の上界ではなく、並べ替え＋総量一致も tokenizer による単独計数ではない。入力の byte 上限は host 入力に限り、入力 token の停止線は実 usage 取得後なので送信済み分で超え得る。HTTP 内訳は offline 観測で、live の通信は採取しない。

**1B-b1 暫定逸脱の解消実績（限定されたオフライン検証）** — planned handoff での catalog 変更は PR #1457（受入 head `9cb592eb`、merge `c1ba2604`、最終 Reviewer run-01m91snfh3mkmmd8bak5xaq2h3）、non-handoff cold restart での変更は PR #1476（受入 head `150af649`、merge `de5a47aa`、最終 Reviewer run-01m925t4q70edyq4yaxvqhs1ej）で受け入れた。要約による verified restart と catalog 変更が重なる場合は PR #1514（受入 head `6fde0924`、merge `774d7db`、最終 Reviewer run-01m94s64bbtbdfzvn8tmajdktn）で受け入れた。各経路で、根拠のある catalog 変更を無条件に拒否せず、現 catalog を使うための検証を追加した。これは該当するオフライン試験とレビューの実績であり、実アカウントでの live cache hit、またはここに列挙したもの以外の restart・要約理由が同じ条件を満たすことを示すものではない。host 履歴・affinity の維持と次の通常 turn の prefix 再利用は、3 経路とも Reviewer 判定の記録から個別には裏付けられておらず、未検査として扱う。段階 2 の診断の非露出は、実際の lead/user 画面と保存済み host 履歴の読み戻しまでは検査しておらず（`sidecars/claude-agent-sdk/GATE.md` の該当節）、段階 2 の live は測定 harness に限り、製品で live を一般に有効にするのは、この検査を PR3 の前提として済ませてからとする（lead 判断）。

## 段階 2：実アカウントでの実測の結果と決定（2026-12-09）

Status は Proposed のまま。上の決定と記録は書き換えず、段階 2 の実測で得た結果と、その間の本人決定を追記する。アカウントは別名 `personal-org` とし、メールアドレス・UUID・token・生の入出力は記録しない。

### K11 の決定

`question-78549d98f389bcad78b79cf31bfcfb96-0`〜`-4`。

| 項目 | 本人の回答と内容 |
|---|---|
| `-0` 許可 | 許可する。対象は personal-org（max）。SDK 経路のみ（Claude Code 2.1.329、SDK 0.3.329、`claude-sonnet-4-6`、effort low）。推論は SDK で最大 6 件（直列 A1→B1→A2→B2 の後に並列 2 件）、同時は最大 2 件、最初の公式接続から 20 分、native は 0 件。入力は 1 件 98,304 bytes までの固定の合成 fixture、出力は 128 tokens まで。cache の合否は各 follow-up の read ≥ 初回総入力 − 32。429・通常枠の警告・課金や認証の疑い等で止める。 |
| `-0` 401 の数え方 | 案 A。上限は処理された推論で数え、401 で届いた分は別に記録する。401 が 1 回でも返ったら全体を止める。 |
| `-1` | A。本人が契約画面で Extra Usage が off であることと 5h・7d 枠の余裕を確認済み。判定不能のときに限り、同じ枠の中で識別子を替えて直列 4 件を 1 回だけやり直せる（やり直すと並列は未測定になる）。 |
| `-2` | B。TTFT の native との比較だけを事前に免除する。SDK の値は報告するが PR3 の判断には使わない。 |
| `-3` | B。PR3 の並列条件を変更する（下記）。 |
| `-4` | B。PR3 の Extra Usage の運用条件を変更する（下記）。 |

**追加の許可。**

- `question-28c0976bdd956d75d6c40ddab22355a0-0`（B）：この測定に限り、通常枠の `allowed_warning` では止めず記録だけにして続行する（#1616 の `quota_warning: record`）。429・rejected・overage の兆候では引き続き止める。
- `question-4c0f912da063e795d21b8d1411ac988f-0`（A）：今回に限り SDK を 6 件とする。
- その後の再実測の許可：
  - `question-7db10bd11004fefcafbca7ec42da5b8e-0`（A）：3 回目の判定不能の後、規則修正の PR を経て再許可で測り直す。
  - `question-c391cb5e1b8a502e78ea2214012d8f1c-0`：4 回目。
  - `question-73e0ed3d7172afc69d80d21c7843a49e-0`（A）：4 回目の識別子検査での停止の後、判定を値で行う修正の PR を経て再許可で測り直す。
  - `question-71aeeb0f9a68fbb0014de755996ae566-0`：5 回目。
  - 4 回目・5 回目の許可は、対象 personal-org（max）、SDK 最大 6 件、同時 2 件まで、20 分以内、401・429・rejected・overage で停止、警告は記録のみ、判定不能は 1 回だけやり直し、期限は翌日（JST）の 23:59。

### PR3 の条件の変更

- **並列（`-3` B）：** 条件を「host が 2 件を同時に送り、両方が完了し、応答が混線しない」に変える。サービス側で 2 件が同時に処理されたこと（上流での重なり）は「未確認」と書き続ける。並列を送れなかった場合は未達。この回答は既定の切替えや native の廃止の許可ではない。
- **C8（`-4` B）：** 今回の契約画面の確認を普段の運用には流用しない。次を運用条件とし、PR3 の前に記録して製品で守れることを検証する。(1) account ごとに本人が契約画面で確認する。(2) 設定や account を変えたときは確認し直す。(3) 起動時の拒否と、課金の信号が出たときの停止を併用する。自動で off を保証する仕組みはない。
- **TTFT（`-2` B）：** native との比較式は適用せず免除。

### 実測の経緯

1. **1 回目：** socket のパスが長すぎて spawn に失敗した。推論は 0 件。
2. **2 回目：** A1 は完了したが、通常枠の quota 通知が `allowed_warning` だったため停止条件に当たって止まった。通知にどの枠か・使用率は含まれていなかった。→ #1616（警告を記録のみにする指定）。
3. **3 回目：** A1・B1 を 2 組完了したが、B1 の read が 2 組とも 0 で、計画の規則により `NoSharedHit` として判定不能になった。原因は、`system[0]` の billing header が session ごとに異なり、session をまたいで共通の prefix が構造上ないこと。→ #1633（3e0ec164）。
4. **4 回目：** A2 の read は 2498 で、合格線 2469 を超えた。しかし識別子の判定が行全体の完全一致だったため、そこで止まった。→ #1639（a1b572b7）。判定を値で行い（小文字化・空白の正規化の上で、自分の値があり相手の値がない）、記録は本文を含まない bool 2 つにした。
5. **5 回目：** 全項目を完了。推論の累計は 14 件で、401・429 は 0 件。

### 5 回目の結果（a1b572b7、`claude-sonnet-4-6`）

- **A2・B2：** どちらも総入力 2557、read 2498、合格線 2469 で合格。
- **並列 A3・B3：** 完了し、混線なし。read 2554／総入力 2622。重なりは host 側で約 0.9 秒。サービス側でも同時に処理されたかは未確認。
- **TTFT（ms、参考値）：** 初回 2069／3854、warm の 2 回目 953／2246、並列 2021／882。
- **信号：** 通常枠は allowed、seven_day。使用率は届かず、警告は 0 件。overage_status は rejected で、使用の兆候はない。再送の通知もない。
- **未測定：** サービス側の並列の重なり、native との比較。
- **測定票：** `~/.local/state/evorch-sdk-stage2/sheets/`。

### 警告の解釈

`allowed_warning` は事前の通知で、拒否ではない。そのため（`question-28c0976bdd956d75d6c40ddab22355a0-0`）記録だけにして続行した。既定で止めるかどうかは別の issue で見直す。

### 段階 3 に進む条件の判定

| 条件 | 判定 |
|---|---|
| 通常ターンの cache hit | 満たした |
| 並列での独立性（変更後の条件） | 満たした |
| 401・429 なし | 満たした |
| TTFT | 免除（`-2` B） |

### SDK MCP catalog 順序の実測と判断（PR #1654）

PR #1654 の offline E2E では、pin した Claude Code CLI 2.1.329 は MCP tool を完全名の名前順で wire に載せ、host 側の宣言順は wire に反映しなかった。bridge の `mcp.mjs` は宣言順のまま渡すが、CLI による並べ替えは最初の送信から一定で、再照合後も turn をまたいでも変わらなかった。cache prefix の安定性に必要なのは変わらない順序であるため、SDK backend における「順序付き catalog の維持」は CLI が決める名前順が変わらないことを指し、この性質を試験で検査する（#1654）。宣言順自体を wire に出すことは求めない。CLI の版を変える際は、この順序規則も再確認する。

## Auxiliary requests on the SDK backend (PR-A, 2026-12-11)

Status stays Proposed. This records the decision for the first of three follow-up PRs (PR-A: title, routing and escalation review; later PRs add web search and /btw and will append their own sections). User decisions: `question-437990f97879e33bc5e2da5d3ac4101b-0` (A: handle auxiliary requests on the SDK instead of pinning a native profile), `question-615ecf89a5c2c970e09e279cb9f522d4-0` (A: bundle updates are verified offline only, with no new live measurement) and `-1` (A: two auxiliary slots separate from N, bounded waits, unconfirmed stops keep their slot).

1. **Disposable auxiliary sessions.** Title, routing, escalation review, user simulation and judging (the last two added by the 2026-12-23 amendment below) each start a new SDK session per request (new session ID, scratch-only config directory, `tools: []`, no MCP server) and end it after one answer. They do not touch the run's resident session, `RunDir`, binding or transcript copy, and they never resume or seed from a run history. This is not a second resident session: ADR §1 (no sharing a parent session with auxiliary inference) is kept.
2. **Auxiliary slots.** At most **2** auxiliary process trees run at once, counted outside the resident limit N and outside the credential-check slot (so the total is at most N + 2 + 1; the check slot keeps its existing behaviour, a place returned even when the stop of its process is not confirmed, so this bound counts only trees confirmed or kept counted, not a check process that may still run). Waiting is FIFO and bounded by one deadline that covers the slot wait, the spawn and the turn. A tree whose stop cannot be confirmed keeps its slot occupied until the core restarts, and the deadline error says how many slots are held that way. One owner holds the permit, the scratch and the child from the launch request until the stop is confirmed; a cancel before the child handle exists stops the spawn rather than leaking the tree. Requests are owned by a run and are cancelled when that run ends or its thread is deleted.
3. **Review output format.** The CLI-synthesized `StructuredOutput` tool is allowed **only** as the output format of the escalation-review, user-simulation and judging sessions (no MCP, no external effect, one inference, a valid non-null `structured_output` required). It is not a precedent for any other built-in tool; ADR §4 stays an empty built-in tool set for the run session.
4. **No silent re-routing of a review.** If the SDK cannot do structured output at all (decided before anything is sent), the review goes to the profile named by `sdk_fallback.structured_output` on the subscription profile, or is refused when none is named. An invalid output, an authentication failure (including a 401 the pinned CLI recovered from internally), a 429 or an unknown outcome refuses that review, even when the routing chain names a next member; nothing is re-sent as prompt-only and nothing goes to native.
5. **Amendment 2026-12-23 (#2007): user simulation and judging.** Eval user simulators and judges (`user_simulation` and `judging` requests) run on a managed SDK profile, and the SDK client used to refuse them on their first request. User decision (lane question `question-fea4611a8e14ccd549e1fd837d3dd14f-0`, A): they are served by the same disposable auxiliary sessions as title, routing and escalation review. Each is one inference in a new session with `tools: []` and no MCP server, may use `StructuredOutput` as its output format (point 3), shares the two auxiliary slots (point 2), and never shares or resumes the run's resident session. Host-owned permissions, the canonical record, the tool catalog and the logical run affinity are unchanged, and a refused, invalid or unknown-outcome request is never silently re-sent to another member or to native (point 4 applies). Every other non-agent purpose (compaction, web search outside its own session, image generation, and `/btw` outside its fork path) stays refused on the normal stream path.
6. **Bundle updates.** The bridge frame protocol moves 9 → 10 with no compatibility layer; the core rejects an older bundle at the handshake. The new bundle is accepted by an offline run of the cache, boundary, authentication-boundary, resume and bridge suites. No live measurement was made for it; the stage 2 live result above remains the record for bundle `a1b572b7` only. The configured bundle path is updated as described in `docs/providers.md` ("Updating evorch").

## Web search on the SDK backend (PR-A2, 2026-12-11)

Status stays Proposed. Second of the follow-up PRs. User decisions: `question-615ecf89a5c2c970e09e279cb9f522d4-2` (A: the SDK's built-in `WebSearch` is allowed as an exception to §4, for web search only), `-0` and `-1` (as above; the search session shares the two auxiliary slots).

1. **§4 exception: `WebSearch` only, in a disposable search session only.** A `web_search` call that the host's agent loop has allowed and dispatched is answered by one disposable session of the kind above, started with `tools: ["WebSearch"]` and `allowedTools: ["WebSearch"]`, no MCP server, a fixed instruction and a fixed turn limit. The core checks the tools the CLI reports at init and ends the session if they differ. The run's own session keeps an empty built-in tool set. The exception does not extend to any other built-in tool and is not a precedent for one. The Claude Code's own egress stays limited to the official destinations; the search is done by the service (the nested `web_search` request goes to the same inference host).
2. **One search is more than one upstream request, and one completed turn is not one request.** The pump treats the first completed assistant turn that asks for `WebSearch` as the search being asked; the result, the nested request and the continuation are part of the same answer. A second search, an answer without a search, or a search that lists no hit is an error. Usage is the sum the CLI reports per model (the nested request included), and the hit titles and URLs come from the CLI's tool result, bounded in count and length.
3. **No re-routing.** A refused credential (including a 401 the CLI recovered from), a 429, an unknown outcome or a search that did not happen is a tool error. It is not sent to Exa, Tavily, the environment's OpenAI search, another profile or native. The SDK route's search provider does not use the hosted-to-keyless fallback.
4. **When the pinned Claude Code cannot search** (decided before anything is sent), the search goes to the hosted search of the profile named by `sdk_fallback.web_search` (its `default_model`), or, when none is named, the call is refused before dispatch with an error naming that setting. The setting has the same validation as `sdk_fallback.structured_output`.
5. **Bundle update.** The bridge frame protocol moves 10 → 11, with no compatibility layer. The new bundle is accepted by the same offline suites as in PR-A; no live measurement was made. Core and workbench protocol versions do not change.

## `/btw` on the SDK backend (PR-B, 2026-12-11)

Status stays Proposed. Third of the follow-up PRs. User decisions: `question-615ecf89a5c2c970e09e279cb9f522d4-0` and `-1` (as above; a fork shares the two auxiliary slots).

1. **§1 exception: `/btw` only.** A side question is answered by a fork of the run's session. This applies only when the fork starts from a **confirmed position** (a position the host saved and the SDK confirmed, published by the hub when the turn ended), from a copy of the transcript made up to exactly the confirmed bytes into a private directory of the fork's own, under a new session ID, without changing the parent (its transcript, binding, history and session stay as they are; the parent's copy is only read), and without running any tool. It does not extend to §2–§4 (tool, cache and authentication boundaries), to replacing or re-sending a run's history, or to any other request; it is not a precedent for sharing a session with other auxiliary inference.
2. **A published position is only a candidate until it is checked.** Before a fork starts, the question's own conversation is judged against the position: the instruction text, tool catalog, model, generation settings, profile, account, bundle build and conversation must match (a question about a settled snapshot must match it exactly; one about a run whose turn is still going is answered from the position, which does not hold that turn). Any difference, a position that does not exist (before the first finished turn, after a restart, after the run ended or its thread was deleted, after a summary boundary replaced the session ID) or an account that no longer matches ends the question with an explicit error before anything is sent. The position is held in memory only; it is replaced by the next finished turn and dropped when the run ends. A question that had to wait for an auxiliary slot is judged again, against the run's position at the moment it gets the slot and before anything is created; if the run moved on meanwhile, nothing is copied, started or sent.
3. **A fork is owned like any auxiliary request** (one owner for permit, private directory and child; a cancel before the child exists stops the spawn) and, in addition, by the parent run: ending or deleting the run cancels a started fork, stops its tree, removes its copy and ends the question with an error. A launch that has begun can never publish or start after the parent ended.
4. **A tool the fork asks for is never answered.** The bridge kills the CLI as soon as the fork's assistant turn asks for a tool (before the CLI can run or reject it and infer again), and the host ends the question as a refused tool call; no MCP result is returned and no dispatch happens, for a tool of the catalog as well as for a name the CLI would reject by itself. The fork's own cache hit is not guaranteed; the run's prefix and cache baseline are not changed.
5. **Bundle update.** The bridge frame protocol moves 11 → 12 with no compatibility layer. The new bundle is accepted by the same offline suites as in PR-A; no live measurement was made. Core and workbench protocol versions do not change.

## Observation before stage 4 (2026-12-12 to 2026-12-19)

*(Superseded by Stage 4, 2026-12-19.)* Status stays Proposed. Stage 4 (removing the native backend) is not approved. This section only fixes how the 7-day observation that precedes asking for that approval is run and judged. User decisions: `question-7139ea361c5b95d56b593e90cadf52d5-0` (A: observe for 7 days from today) and `-1` (tally only what ordinary evorch use already recorded; no extra measurement on a real account).

**Period.** From 2026-12-12T01:28Z to 2026-12-19T01:28Z. The default switch (PR3, `49de1caf`) and the fixes it relied on (PR-A #1701, PR-A2 #1706, PR-B #1718, #1722, #1724, #1726) are merged before the start; the running build must contain `fdad3aa7` (#1726).

**What is tallied (read only).** Failed SDK requests and their kinds; 401 and 429 counts; cache read against total input; any run or request that went to native without the profile asking for it.

**Commands.** Run the `evorch` of the same build as the running GUI. `inspect` opens the store (default `~/.config/evorch/evorch-events.db`, or `--db <path>`) read-only and never migrates it. On `schema version N is older`, open the current GUI once; do not migrate here (harness-diagnosis skill).

```sh
S=1797038880000000000 E=1797643680000000000   # 2026-12-12T01:28Z, 2026-12-19T01:28Z (Unix ns)
M=1797341280000000000                          # midpoint, for --around with --window-ms 302400000
evorch inspect stats requests --since $S --until $E --format table   # per provider/model: attempts, failed, input_tokens, cache_read_tokens
evorch inspect stats events   --since $S --until $E --format table   # Provider/RequestFailed, CooldownStarted, FallbackTriggered, ProviderFallback counts
evorch inspect events --around $M --window-ms 302400000 --limit 500 --contains RateLimited   # 429s
evorch inspect events --around $M --window-ms 302400000 --limit 500 --contains Http          # Http failures; payload failure.status 401
evorch inspect events --around $M --window-ms 302400000 --limit 500 --contains Auth          # auth failures
evorch inspect events --around $M --window-ms 302400000 --limit 500 --contains anthropic-messages   # native or API-key requests
evorch inspect run <run-id>                    # usage_requests (failure, cache_read_tokens), context.config_json.route_pins
```

- `--contains` matches one string value, so read `provider`, `profile` and `protocol` in each hit and drop other providers. The SDK backend's requests carry `protocol` `claude-agent-sdk`; native ones carry `anthropic-messages`.
- *(Superseded by Stage 4: only `agent-sdk` remains.)* A run's backend is the `@backend` entry of `route_pins` in `inspect run`: `native` or `agent-sdk`. The cache read against total input of one run is `usage_requests` there.
- Baseline for 429: the same `stats requests` call over the 7 days before PR3 merged, `--since 1796316540000000000 --until 1796921340000000000`.
- Process-level failures that left no event are in `~/.local/state/evorch/logs/`.

**Propose stage 4 only if all hold.**

1. No unresolved failure caused by the SDK backend (each failure is external or transient, or its cause is fixed and merged).
2. No 401 without an explained cause, and no run lost to one. 429 per attempt is not above the baseline.
3. Ordinary follow-ups hit the cache: in at least three long SDK runs, `cache_read` of each ordinary follow-up is at least the previous request's total input minus 32 (the §3 rule; first turns and boundary turns are excluded), and the aggregate ratio shows no persistent zero.
4. *(Superseded by Stage 4: no native backend exists.)* Zero unintended native requests: no new run pinned `native` on a profile that does not say `backend = { type = "native" }`, and no `ProviderFallback`/`FallbackTriggered` from an SDK profile to a native one. Runs that began before PR3 or are on an explicit native profile are not counted.

**Stop (do not propose) if** any of these fails. The lead then reports the cause to the user and asks whether to fix and restart the 7 days.

**What remains for stage 4** (each needs the previous one; *completed by Stage 4 on 2026-12-19*):

1. Lead reports the observation to the user and asks for approval to start stage 4.
2. A native-removal plan, including what happens to a run still pinned to native (ask the user before merging, per the compatibility policy in `AGENTS.md`).
3. Plan-review of that plan.
4. Implementation PR in a worktree; the native cache gate and the `AGENTS.md` wording "native Claude subscription while it exists" go with it.
5. Final review (at most 3 rounds, `AGENTS.md`).
6. Merge, then change this ADR's Status to Accepted.

**Outcome (recorded 2026-12-19).** Not available. The lead's report of the 7-day tally is not in the repository, and the thread records searched on 2026-12-19 do not contain it. This ADR therefore states no tally result and no pass or stop decision, and none is estimated. The lead should add them here if available. The user's retirement approval (see Stage 4) is recorded separately and does not state the tally result.

## Managed sign-in and a bundled bridge (2026-12-14)

Status stays Proposed. This section records how a Claude subscription becomes usable on the SDK backend without hand-written config, so that a missing setup is a clear refusal and not a #1748-style recovery loop. It changes none of the cache gate, the tool-authority rules or the stage 4 conditions above. The work is split into three PRs: PR-A (refusing a run before it starts), PR-B (#1756: the bundle and the sign-in parts, no host wiring) and PR-C (managed profile in the factory, the auth area, the GUI). Where this section says "planned", the PR named is not merged yet. User decisions U1–U5 and U9 below are the lead's records of the user's answers.

1. **The bridge is bundled in the Nix products only (U9).**
   - `evorch` and `evorch-core` embed the store path of the same flake's `claude-agent-sdk-bridge` at build time (x86_64-linux only; other systems embed nothing). The path is in the closure, so garbage collection cannot remove it and updating evorch updates the bundle. The only reader is `bundled_bundle()`; there is no runtime search, `PATH` lookup or download.
   - `evorch-core --print-claude-agent-sdk-bundle` prints the embedded path or `none` (read-only, like `--print-web-ui-digest`). The installChecks of the Nix products compare it with the bridge's store path and with the closure.
   - The CI product-artifact (`scripts/product-artifact.sh`, its manifest and consumers) and any distribution that does not use Nix are **not** SDK distributions: they carry no bundle and a managed Claude profile there reports that no bundled Claude Code is available. This is the "non-Nix distribution is unsupported unless the same verified set can be shipped" rule of §4, applied; CI does not gain Nix in the artifact job for this.
2. **Managed profile (U2).** A managed Claude profile lives in `<config dir>/claude-agent-sdk/p-<hex32>/` (the config dir resolved first; `hex32` is a digest of the provider name, so no name is in a path). It holds `account` (the account the profile is bound to, `acct-<32 hex>`, private, at most 64 bytes, one link) and `store/` (the CLI's credential store). One profile is one account. Readiness is read from disk each time and never cached: no record and no store means sign-in required; a record without a credential means sign-in required, bound to that account; both means ready; **a store without a record is "binding lost"** and is refused, never repaired by a sign-in; an unreadable or rule-breaking record is refused too. The next step shown for the last two is to add a new provider. The record is not versioned, and a record that cannot be read disables only its own profile (`AGENTS.md`, compatibility policy). The listing of models (`list_models`) stays a static check; whether a profile is signed in is judged per request and a failure is never stored.
3. **Sign-in method (U1).**
   - The pinned Claude Code's own `claude auth login --claudeai` runs in the same bwrap, relay, spawn ledger and guard as an inference launch (a `login` launch of the bridge). The bridge checks the authorization URL against a closed rule (https, `claude.com/cai/oauth/authorize`, a closed set of query keys, the fixed redirect) before it leaves the bridge. The user pastes the code shown after sign-in; the host first compares its `state` half with the URL's and only then writes it to the CLI's stdin. The end is one of `signed_in`, `rejected`, `network`, `cli_failed`; no CLI text, code or token is sent, logged or put in an error.
   - The credential the CLI wrote is moved (one `renameat`, by descriptor) into a check store, and a launch of the CLI that sends no input shows who the service says the bearer belongs to. That launch is judged by the rules of a run's launch (plan login, Extra Usage off, account proven) and bound to no account. The same launch reports the models the CLI offers (`ready.models`: ids only, closed alphabet, at most 128 bytes each and 64 rows); this is the only source of the model list at sign-in (nothing reads the token, nothing is fetched).
   - **The one exception to "the host does not write into the credential store" (U1):** committing a proven sign-in writes inside `store/` exactly once, one `renameat` of the checked credential (and creates the empty `store/` directory when it is missing). The account record, its temporary file and the staging areas are outside the store and are the host's own. The commit order is account record first (written and made durable), then the store, then the credential, so no failure before the last step can leave a credential nobody can name or a profile that shows as ready.
   - Cancel is accepted while the page is being prepared and while waiting for the code; once the code is accepted the exchange and the check run to their limits (60 s and 75 s). One sign-in at a time in the whole core; a tree that cannot be confirmed gone keeps the slot until the core restarts.
4. **A different account is refused (U3).** A profile takes only the account it is bound to. Signing in as another account writes nothing and shows "To use a different account, add a new provider." Adding a provider again under the same name takes the existing store only when the account is the same.
5. **Add flow: sign in before Save.** A new Claude provider is signed in as a draft before it is saved, so the models can be listed from the account and no placeholder model has to be saved. The proven sign-in is kept without a process or slot (a staging area directly below the managed root, `signin-<16 hex>`, which belongs to no profile) for 30 minutes, one per core, and is dropped on cancel, on replacement, on expiry, on shutdown and by a cleanup at start. Nothing is written to the config or to a profile until Save. Save, under the settings writer's lock, validates, re-checks that the draft is still held, prechecks the target profile (a free name or the same account passes; another account, a lost record or an unreadable one is refused and nothing is saved), writes the config, then commits the sign-in as in 3, and removes what is left. If the commit fails after the config was written, the provider exists, shows "sign in required" and is never shown as signed in. This is the pattern for providers added later; Codex is to be moved onto it separately (#1752). (The parts are in PR-B; the host and GUI wiring is planned in PR-C.)
6. **Missing setup is refused before a run starts (U4).** When the member a run would use is not set up (no sign-in, no bundle, an unsupported platform, binding lost, an unreadable record), the run is refused with a typed permanent error before anything is sent or spawned. It does not move to another member, does not fall back to native, an API key or the keyring, and does not enter a recovery loop: an unstarted lane gets a start block with the reason; a started lane's recovery episode is suppressed after the first refusal with one needs-human report, and resumes when a person continues the lane chat after signing in. Members that a capacity or quota scan would not have chosen are skipped as before. The Settings assistant shows the sign-in step in place and does not start a thread. (Planned: PR-A and PR-C.) Moving to the next member automatically was not decided here; the 2026-12-23 amendment below (#1947) decides it for a role chain only.

   **Amendment 2026-12-23 (#1947): a role chain passes by a member that cannot serve here.** User decisions (the answers saved for #1947): fix both a backend that is not set up and a client that stands in for one that could not be built; change only the role-chain fallback; include user simulation and judging; skip a pinned member that loses its sign-in mid-run through the existing model switch; leave eval preflight alone; leave missing environment credentials out.
   - *Scope.* A role-chain request is one with no explicit model selection that is neither a final review nor an escalation review, and is neither a recovery boundary nor the release of a held rejection. When such a request's member is known, before anything is sent, to be unable to serve here (its SDK backend is not set up, or its client stands in for one that could not be built), the member is skipped without sending, scoping or launching anything and the request moves to the next member. Nothing was sent, so this is not a re-send (point 4 of the auxiliary requests section stays as it is). Every purpose of such a request is covered, user simulation and judging included. The reason is shown on the fallback (event and transcript row), in one Warning, and in the log; when no member remains it is an Error.
   - *Admission.* A new run whose selected member is not set up is admitted when any other member of its chain can serve; it is refused with the typed `SetupRequired` (lane, NACK and federation as before) when none can. The judgement of the other members is made locally, on a copy of the run's affinity, without a catalog lookup. An explicit selection, a final review, an escalation review, the admission of an unfinished SDK boundary and recovery are refused exactly as before.
   - *At the send.* When every member that was skipped was not set up, the run ends with the first member's `SetupRequired` (the user has to act); when the reasons differ, it ends with one model error listing each reason in scan order. A failure after a send never moves a run on.
   - *First selection under capacity.* A head that cannot serve here is never the run's choice, whether its quota stops it, it is full or it is free: it is not taken with a slot and does not hold a new run to wait on it. The run is pinned to another member with the same notice. How a healthy member is waited on is unchanged.
   - *Sign-in lost mid-run.* A run pinned to a member that lost its sign-in is moved by the existing model switch to the next member, with the notice, and stays pinned there. This adds no boundary and no history replacement: the cache rules of the role-chain model switch apply as they do for any switch.
   - *Out of scope.* Eval preflight is unchanged (eval config pinning is a separate issue), as are missing environment credentials.
7. **Bounds and versions.** The process-tree bound of the auxiliary slots section becomes at most N + 2 + 1 + 1: the sign-in adds one tree at a time (the login tree and the check tree never exist together). The bridge frame protocol moves 12 → 13 (PR-B) with no compatibility layer. The workbench protocol version moves for the sign-in and draft messages in PR-C (52 planned; the number is taken at merge from what is free). The product manifest does not change.
8. *(Superseded by Stage 4.)* **Native stays only where it was chosen.** The native Claude backend remains for profiles that say `backend = { type = "native" }` and for runs already pinned to it. A new Claude profile is managed. SDK operations never touch the keyring: for a managed profile the key field, Sign out and credential deletion are not offered and the host refuses them; there is no Sign out of a managed profile. **Stage 4 (removing native) is still not approved**, and nothing here lowers the conditions in "Observation before stage 4".
9. **Out of scope.** The one-time Restart that a brand-new environment needs after its first provider is added (#1750); moving the Codex Add flow onto draft sign-in (#1752); native removal; automatic move to the next member (except the role-chain skip of the 2026-12-23 amendment to point 6); cleaning a profile's store when a provider is deleted; platforms other than x86_64 Linux; managed profiles in eval or offline runs; distribution of the SDK outside the Nix products. A real-account check of this flow is a separate, user-approved step; its result is recorded here when it is made, without identifiers.

**Real-account check (after PR #1794 merged at `d3c34a9a`).** Using evorch built from `main` with Nix in the user's own environment, a new Claude subscription provider was added through the GUI (**Add → Sign in → select model → Save**), leaving `backend` and `sdk_live` unspecified. A two-turn conversation succeeded. Read-only `evorch inspect` confirmed the run's backend pin was `agent-sdk`; native was not used. Turn 1 had 5,356 input tokens and 5,354 cache-write tokens. Turn 2 had 7,155 input tokens and 5,354 cache-read tokens, covering 99.96% of the previous turn's input (a 2-token difference, within the 32-token tolerance). The initial plan was to check with an isolated empty config directory, but the check used the user's current environment because there was no procedure for connecting the GUI to a different core.

## Calls outside the catalog (2026-12-16; updated by PR #1851 / #1844)

Status stays Proposed. This section records how the SDK backend handles a tool batch whose calls are all outside the host catalog, which the Claude Code CLI itself rejects. PR #1851 extends the hold/release handling to address issue #1844. It adds no persistent format or lock, and changes no other backend.

**Scope.** It applies only to a request actually answered by the resident SDK backend, on the pinned build, when the finalized batch contains only calls whose names are not host tools (a bare name such as `GetTask` or `Bash`, or `mcp__evorch__<name>` for a name that is not in the catalog). The CLI answers each such call with its own rejection text and sends no MCP request, so nothing runs. Fail closed: a batch mixing host and outside calls; a third outside batch in a row; a resumed, moved or boundary session without a verified position or with a recorded catalog change; a later request while a boundary's first answer is unacknowledged; an unpinned build; any verification mismatch.

1. **Hold and release (D3, K1; PR #1851 / #1844).** The bridge holds the CLI at its `PostToolBatch` hook (`onFailure: "block"`, no EOF to the CLI, kill-first on every stop path) and reports the batch with the CLI's rejection results. The host verifies the finalized batch, the hook, the CLI results (no MCP request, no failure hook, IDs and inputs equal, the standard text of the pinned CLI, at most 8 KiB) and the pin (the SDK, Claude Code, `sdk.mjs` bytes and CLI hash, protocol 14). Held on the live session (turn after a confirmed position, or after host results), a fresh session's first request, a resumed or member-switched session with a verified position (turn only), and a host-summary boundary's first request — released only after the pair's snapshot is committed and, separately, the first answer acknowledged; at most two releases in a row. When a released call used the bare name of a catalog tool, the bridge's hook also returns `additionalContext` naming the exact tool to call (`mcp__evorch__<name>`). The CLI appends it to its own session as a system entry; the rejection results, the canonical record and the limit of two releases are unchanged, and nothing is run under the bare name.
2. **The record is the pair, and it is the CLI's text (K11).** The canonical history gets one assistant message whose calls are renamed to the reserved name `sdk_unavailable_tool` (original inputs kept), followed by one `ToolResult` per call with the same ID and the CLI's verbatim text, `is_error = true`. This is the only exception to rule 3 above ("the SDK's echo is not recorded as a new ToolUse or ToolResult"): the host creates or rewrites no result, adds no alias, and no tool is run. The reserved name maps to no tool. A catalog that contains it is refused.
3. **The release needs the saved pair (K4, K12, K13).** The round that adds the pair saves the history and only a confirmed save arms a release. A later release requires the first answer to be acknowledged; at most two releases may occur in a row. The release sends the committed history unchanged: input delivery, compaction, plan reminders and the safe points wait for the round after it. Budget, lane activity and goal checks are made as for any request. The provider releases only a request that matches what it holds (same assistant message, results equal to the CLI's text, no queued input) and only after the runtime's fence says yes. The fence reads the run's Stop/Cancel value and then the clean-retirement flag (both monotonic); a stop before that read writes nothing, and a stop after it allows at most that one request and no resend.
4. **A history that ends in the pair is never continued (K2, K3, K13).** The answer is derived from the saved history alone (`sdk_rejection::pending`: the last assistant message has only reserved-name calls and each has the CLI's error result after it). While it is true the run is refused with "stopped while an SDK rejection was being continued; it cannot be continued" on every entry: chat restore, restore delivery, seeded chat, answered-child continuation, the start of a restored run and the loop head. Nothing is sent, summarised, replaced, routed to another member or published (the request builder, compaction and context replacement refuse it too). Once the response after the release is committed, the pair is no longer the end of the history, and the existing rules apply again (including the existing Waiting-tools restore).
5. **Failures (K7, K15).** A refusal before the release is written writes nothing. A failure after the write started, or a 429, is an outcome unknown: the session is dropped, nothing is resent, and the error is a request failure that is never eligible for fallback, a model switch or a summary.
6. **Secrets and diagnostics (K6).** Before anything enters the history the assistant message and the results are checked for credentials by the same redaction the store applies (zero redactions). `ProviderToolOutsideCatalog` (Warning) records held/refused batches with sanitised names and closed reason codes; never inputs, IDs or text, never model input. The provider message orders fixed text, reason code, names and omitted count within 160 characters; full names are guaranteed only in the diagnostic. Every host call of an SDK answer is checked against IDs the history already used before it runs.
7. **Cache (K10).** The release is an append to the same SDK session. The sent history, ToolResults, tool catalog and logical affinity key do not change. The release request, the next normal turn and the first turn after a restart are each checked to reuse the whole previous input.

Out of scope: recovery of a thread stopped while a boundary's first answer is unacknowledged; aliases; other backends; server-delivered managed settings; display events. Resuming or moving a session requires a verified position and an unchanged catalog, as stated in Scope. The window in which a run cannot be continued is from the saved pair to the committed response after the release (stop, process death or an unknown outcome in between); it exists only for pairs this change creates.

## Request-slot order for SDK-capable profiles (2026-12-18)

*(Superseded in part by Stage 4: profiles now have only the Agent SDK client. The FIFO contract itself remains current and is proven on the SDK mock.)* Profiles that have both the native and the Agent SDK client (`anthropic-subscription` over `anthropic-messages`) hand out `max_concurrent_requests` slots in arrival order. Waiters queue tickets; a returned slot is given to the head ticket under the registry lock and counted at once. The mode comes only from the configuration the core applied (at start or at a successful reload), changed together with the limits in one step. When such a profile stops being SDK-capable, loses its limit or is deleted, its queued waiters are still served first and in order, and a given slot is never taken back. Other profiles keep the wake-all-and-race behaviour. A full resident table does not refuse a new or resumed SDK session at once: the request waits in a first-come, first-served queue (see "Waiting for a resident place (2026-12-18)").

## GUI setting for resident session limit (2026-12-18)

The native GUI can now change `max_resident_sessions` from Settings > Providers on
a Claude subscription profile that runs on the Agent SDK. Saving writes the setting
and reloads models in one operation, so it takes effect without a core restart.
Lowering the limit never evicts live sessions. A full table queues new sessions instead of refusing them at once (see "Waiting for a resident place (2026-12-18)").

## Waiting for a resident place (2026-12-18)

- **Who waits.** A new or resumed SDK session of a main agent call waits for a resident place when the table is full. Only the first attempt of that call waits, before anything is offered, recorded or sent. Staging, later attempts, fallbacks within the same invocation and release rounds are single tries, except a restart summary (EX-1): they take a free place or are refused at once. A fallback that needs a new place is refused immediately. A restart summary made through `compact_restart` (5a, including a foreground `delegate` wave (5b), 5c-U and 3b) also waits here before anything is prepared; its staging launches on the granted place.
- **Place handed over on a 429.** When an ordinary request is refused with 429 and its session is retired for a member switch, the place it held goes to the run's next launch, not to a waiter. A member-summary staging launch never waits.
- **Status.** A waiting request shows its run as `Running` with waiting kind `ResidentSession`. This is distinct from `ProviderCapacity` (a wait for a request slot). The host and the GUI tell them apart. A waiting restart summary shows the same way. `thread_read` shows `waiting: "resident_session"` on the root run as well as on child runs.
- **Stall.** A queued request other than a restart summary ends in the error phase if it gets no place for 30 minutes. The 30 minutes start when it is queued and restart at every place the core grants. A stall is not a provider failure: nothing is sent, no session starts and no fallback or cooldown applies. The message names the limit, the counts (resident and waiting) and the remedy: raise `max_resident_sessions` and reload the configuration. **Exception EX-1 (restart summary).** A waiting restart summary never stalls: it waits until a place is granted, the run is cancelled, a quiesce withdraws it, or a clean stop retires the run. A stall would end the run in the error phase, and a restart summary cannot be resumed by hand afterwards.
- **Reload.** Raising the limit and reloading grants the freed places to the waiting requests in order. Lowering it cancels no live session; it only refuses new places.
- **Clean stop and restart.** A waiting request is withdrawn at the clean stop's acknowledgement, before anything is sent, offered or recorded. The run is then sealed like any other and resumes after the restart. If the stop leaves it out, it resumes by hand (`resume_chat`); this is not guaranteed for a restart summary. If the quiesce is cancelled, the request asks again and joins the end of the queue. A waiting restart summary is withdrawn the same way and acknowledges before its next model request; if the stop retires the run without that acknowledgement, it leaves the wait without an error. After the restart it is summarized again only on verified evidence: as a completed tool batch (5c-U) only if the host holds a result for every call of the last batch; 3b is judged again at the next activation.
- **Known limitations.** Not covered by this change:
  - no eviction, no priority between runs, no wait-cycle detection;
  - the queue is not persisted, and a queue position is not kept across a restart or a cancelled quiesce;
  - total waiting time is not bounded: the 30 minutes restart at every grant;
  - a restart summary's wait has no time bound (EX-1); while it heads the queue, the requests behind it can still stall.
  - withdrawal covers only the resident-place wait, not a request-slot wait.
- **#1905.** Resolved by #1938: the restart summary waits in the queue (EX-1). #1933 found no product hang in a manual `resume_chat`: a finished SDK parent (for example one cancelled while waiting in line) is refused at once (#1820, "cannot be continued in this build"), and a parent still waiting in line returns `Ok` at once and stays queued. The 180 s seen in the A2 probe was `Rig::settle()` waiting on a child run that was still alive. Regression tests: `resident_summary.rs` (#1941).

## Stage 4: native backend removed (2026-12-19, PR #1940)

This section records the retirement of the native Claude subscription backend. It supersedes the passages marked above. The rest of this ADR stands.

**Decisions**

- User: retirement approved. No migration. `backend = { type = "native" }` is an ordinary config error. The compatibility skill, its document and its CI check are removed (`question-57116aced2109fb405922893fd76d721-0`; lane `qgroup-eb67ac37c4394f8f049aa99094f79f73`).
- Lead: this ADR's Status is Accepted, recording this decision and its history (`question-3128f411aef10a0669648920d305567c-0`).
- Lead: leftover native keychain tokens get no code. Their manual removal is documented below (`question-3128f411aef10a0669648920d305567c-1`).
- Plan decisions (plan v3, after a second plan-review with conditional approval): a run pinned to `native` with no history continues on the SDK (lane decision, accepted), and no retired-backend marker is kept. The SDK-capable arrival-order E2E is ported to the SDK mock in `crates/runtime/tests/claude_agent_sdk_capacity.rs`, not dropped.

**Current state**

- Subscription profiles accept only `agent-sdk`. `type = "native"` is an ordinary config error that fails the whole config load. Saved `@backend` values this build does not know are skipped on restore.
- A run whose saved backend was `native` is pinned to `agent-sdk`. If it has history but no SDK session record, the SDK refuses its first request: the run ends in `Error` with a reason, nothing is sent and nothing falls back. A run with no history continues on the SDK. No history is re-seeded from native to SDK.
- The native cache gate is removed. The API-key wire-prefix gate and the SDK cache contracts are unchanged.
- The SDK-capable arrival-order contract ("Request-slot order" above) is now proven on the SDK mock.
- The native OAuth tokens and the installation identity file `claude-installation-id` are no longer read.
- The native compatibility reference `docs/dev/claude-compatibility.md` is deleted. Earlier references to it in this ADR (Context and the Related line of the Proposed section) are historical; the file remains in git history before this docs commit.

**Leftover native credentials (manual removal)**

- *What and where.* The native client stored its OAuth token bundle, as JSON, in the OS keyring. The service is `evorch` (`crates/sandbox/src/keychain.rs`), and the account is the old profile's `credential.account`. This build does not read, write or delete these entries. The installation identity file `claude-installation-id` is left on disk and is not read.
- *Check shared accounts first.* Entries are keyed by account only; the config's `service` value plays no part. Before deleting, read the user config and every project config, and confirm that no other profile (for example an API-key `anthropic`, Cursor or Codex profile) uses the same `credential.account`. Deleting an entry also deletes that profile's credential.
- *Remove by hand.* The user runs these; evorch does not.
  - Linux (Secret Service): `secret-tool clear service evorch username <account>`
  - macOS: `security delete-generic-password -s evorch -a <account>`, or Keychain Access (item `evorch`, account `<account>`).
- No command in this document prints a stored value. Do not use lookup or search commands for this step.
- *Basis.* The service/account keying and the Linux attributes come from reading the keyring store sources. They were not checked against a real keyring, and neither PR #1940 nor this docs commit runs keyring commands.
- *No code.* evorch does not clean these entries up.

## Reasoning effort from the session's own report (2026-12-25)

Status stays Proposed. The generation settings of decision 1 pass `reasoning_effort` as the SDK's `effort` option (`low|medium|high|xhigh|max`). Which model takes which level used to come from a static table of the pinned Claude Code; it now comes from the session itself.

1. **Source.** The bridge sends the launched session's `ModelInfo` rows (`value`, `resolvedModel`, `supportsEffort`, `supportedEffortLevels`; at most 64 rows, never a display name) in `ready`. The model is matched by exact `value`, then exact `resolvedModel`. The measurement, the matching rules and the (empty) guard of pairs the CLI reports but does not carry are recorded in `sidecars/claude-agent-sdk/GATE.md`.
2. **Judgement point.** Once per launch, at the end of `launch_session` (and after `start_admitted` for auxiliary sessions), before anything is written to the session. A live session and a held release are not judged again, the credential re-check and sign-in judge nothing, and nothing is remembered between launches or runs. Missing or unusable data refuses an explicit effort and leaves an unspecified one alone.
3. **Refusal.** `ProviderError::CapabilityRefused`: not retried, no role-chain fallback, no cooldown, never an unknown outcome. The synchronous check keeps only the option's syntax, `temperature` and the output limit, with their former behaviour.
4. **Continuation.** A run whose first SDK request never reached the session and was refused on its effort saves one record (`sdk_unsent_first`) in its Error snapshot, which lets the existing "first SDK request unproven" gate admit one in-place continuation. This adds no history-replacement boundary and does not touch `SendMark`; other refusals and requests that may have been sent are subject to case (5) for an eligible finished root; new-run and child continuations keep their existing handling. A session's effort is fixed once it started: a run whose session answered is not given a new recovery for another effort.

## Appendix A: SDK cache-gate rules moved from AGENTS.md (2026-12-18)

AGENTS.md now keeps the binding summary of the Claude Agent SDK cache exception: its scope,
the enumerated host-summary cases with their core invariants, and the E2E and live-check duties.
The four rules below were moved here verbatim from AGENTS.md as it stood on `main` at a5203573,
so that no condition is lost. They are the detail behind the summary. They add no case:
a summary or restart outside the enumerated cases stays refused. If this appendix and AGENTS.md
ever differ, AGENTS.md's enumeration and invariants apply, and the difference is resolved by a
decision recorded in this ADR.

Detail already in this ADR: the cache-gate table in section 3; the 2026-12-05 host-summary section;
the 2026-12-06 copy-verification section (案 M); the live-check decisions in 段階 2 (K11, identifier
rules); and the three-long-runs criterion in "Observation before stage 4".

### Moved from AGENTS.md

- **Claude Agent SDK subscription backend only (ADR 0048)**: apply this exception to requests actually served by the resident Claude Agent SDK backend, not to a provider name or model family. SDK-owned preambles, billing blocks, message serialization and provider-side cache affinity need not be byte-identical. Keep the host-owned instructions, settings, ordered tool catalog, canonical conversation, ToolResults and logical run affinity under the rules above. Append only new input on normal turns; do not silently flatten or reseed history.
- **SDK boundaries**: one host-authorized compaction may take multiple SDK requests. After compaction, resume (including verified handoff) or restart, verify reuse of the prefix established at the boundary on the **next normal turn**. Only at a role-chain model switch may the SDK also change its representation of earlier messages on the first follow-up; verify reuse starting with the **normal turn after that first follow-up**. Record the reason and session/build identities. Preserve the host-side history, model-switch and tools-only boundary rules above, including catalog fingerprints on handoff. A cold SDK cache is not permission to replace host history, change permissions or replay a tool. A checkpoint-looking string is not a boundary.
- **SDK host-summary boundaries**: The following is the only exception to the host-history preservation rules for restart, handoff and cold SDK caches above. It applies only to a request actually served by the resident Claude Agent SDK backend. After verifying run ownership, the host’s confirmed position and the specific boundary evidence, the host may replace the model-visible history once with a host-authored summary and start a new SDK session for (1) a host-authorized compaction; (2) a verified restart if the old SDK turn was open (a sealed wait whose outcomes the host has now confirmed, or a completed tool batch not yet returned to the SDK), if the confirmed transcript copy is missing, or if that copy was written by a different SDK, CLI or Node version; or (3) an authorized role-chain member switch that cannot safely keep the session. Prefer verified same-session resume for catalog or model changes whenever it can carry the change. If the same restart independently proves an effective catalog change, use the current catalog at that one boundary and record both fingerprints. Refuse a run that fails verification; a cold cache, a string or a shorter history authorizes nothing. Preserve the canonical host record, all completed tool outcomes, permissions and logical run affinity; never redispatch a prior call. Host-owned instructions, model/settings and the ordered tool catalog stay under the rules above: the new session changes none of them beyond a catalog change proven at that restart and the model-dependent System sections a role-chain switch may re-select. A failure before checkpoint commit leaves the previous host history and binding in place. After commit, send the first request from that same checkpoint only if no earlier attempt started, or if every earlier attempt was definitely rejected before any model output; never automatically resend a request of unknown outcome. Record the reason, checkpoint and old/new session and build identities, and show the reason to the lead and the user without adding diagnostics to model input. Verify prefix reuse on the next normal turn or, for a role-chain model switch, on the normal turn after the first follow-up. For (3) after a refusal the same core process observed (the SDK reported HTTP 429, the host saw no model output and no tool call of that request, and the old session's process tree was then seen gone), the old transcript copy is discarded, never resumed. Its verification is then limited to: the copy is readable and matches the host's confirmed position up to that position; and beyond it holds no assistant message the host did not receive, other than the CLI's own API-error record. The inputs and tool results the host sent need not be proven equal to the copy; the summary is built from the canonical host record alone. Anything else still refuses the run. Verification is unchanged wherever a copy is resumed, and for ownership, profile, account, catalog and versions, except the profile and account rule for this case (3) boundary stated in the 2026-12-24 addendum below. All non-SDK backends retain every existing rule and gate unchanged.
- **SDK verification**: use the pinned SDK against an isolated, input-derived mock. Independently assert the host input, MCP catalog, call/result pairing and prefix reuse on the turns specified above. Before switching the default, run a bounded, authorized live check with two independent fixed-model sessions and distinct, equal-token-length identifiers in their initial inputs. In **each** session, cache-read tokens on the ordinary follow-up must cover the **previous turn's total input in that same session**, within an agreed counting tolerance (proposed: at most 32 tokens below that total). A hit on the shared preamble or catalog alone must not pass. Keep live checks out of CI. All other backends, including Anthropic API-key clients, retain the full wire-prefix gate and its negative mutation tests.

### Added case (4): a restored run whose tool catalog changed (2026-12-22)

The user approved a fourth host-summary case (question-7db7e84cf8bd976ff51698d57d380293-1). Its scope was decided in question-bbbb72b67de5dba6c9a2240b98502191-0 and -1 (a catalog difference beside a case (2) finding, and any unproven catalog difference) and in question-0ccf49334c4f79d8101a74855a59bf18-0 and -1 (restores with no restart activation). It is implemented in PR #1977 (squash commit 14b6e9dd). The other host-summary rules, the copy checks and the record-keeping above apply to it unchanged.

**Rule.** A restored run whose saved SDK session was started with a tool catalog different from the request's may have its history summarized once into a new SDK session when all of the following hold: the saved catalog is a well-formed digest, and nothing proves the change for a verified same-session resume (no consumed restart evidence and no restored catalog evidence). This holds whatever the builds or the escalation policy. Two forms qualify:

- **Alone:** the catalog difference is the only difference, for a run restored after a planned or cold restart or with no restart activation. The transcript copy is held to the confirmed position as for a resume.
- **Beside one finding:** after a planned or cold restart only, the catalog difference stands beside exactly one case (2) finding (a missing copy, another SDK, CLI or Node version, a confirmed sealed wait, or a completed batch). Both are carried by the same single boundary. The case (2) findings that can stand beside a catalog difference now include the copy-only findings of the 2026-12-24 subsection (item 4 there), after a lone planned or cold restart only.

**Still refused, with the reason shown:** any further difference (profile, account, model, instructions, settings, host history, an extended copy, an altered or unreadable copy outside a lone planned or cold restart (see the 2026-12-24 subsection), unanswered calls outside case (2), a turn or first request of unknown outcome, or an unfinished boundary); for a run with no restart activation, a catalog difference beside a missing copy or another version; a saved catalog that is not a well-formed digest; and a restored catalog claim that the record no longer matches.

**Verification.** The decision is first asked by a read-only probe (`restart_summary_finding` with `recovery: true`). It resolves the run's route on a copy of its affinity and pins nothing; a pin is written only once a summary is made. A record whose catalog digest equals the request's returns before the bundle or the transcript copy is read. The runtime never declares the `Unactivated` boundary fact; it stands only beside the compaction and proves nothing. The E2E tests (`restored_catalog.rs`, `claude_agent_sdk_restart.rs`, `claude_agent_sdk_restart/completed_batch.rs`, `claude_agent_sdk_unsent.rs`) assert, independently of each other, the host input against the canonical record, the new MCP catalog, call/result pairing, that no prior call is redispatched, and prefix reuse on the next normal turn. Negative cases cover an altered copy, a malformed saved digest, and a changed catalog beside a missing record.

**Permissions and the new session.** The new session starts with the current tool catalog only. Permissions are evaluated at dispatch under the current configuration, so the boundary grants and changes no permission.

**Record.** The record holds the reasons (`unactivated`, or the restart kind; `seal` or `completed_batch` if present; and `compaction`), the finding (`catalog_changed`, or the case (2) finding followed by `+catalog_changed`), the checkpoint, the old and new session IDs, the known builds, and both catalog digests (or fingerprints when the restart proves the change). For a run with no restart activation, the old build is recorded only when the record's own catalog evidence names it, and only for that very record; otherwise it is null. The reason is shown to the lead and the user in a diagnostic notice that never becomes model input.

**Interruptions.** A stop before the checkpoint is committed leaves the previous history and binding in place. A stop after the checkpoint is committed and before the new session takes over ends the run with a visible reason, and the refusal then holds at the next request. Nothing is summarized or sent again in either case. The prior calls are never redispatched, and no request of unknown outcome is resent.

### Addendum (2026-12-24): case (3) after a 429 may change profile and account

User-approved interpretation: question-b7d2c1bf956a358069153792e7e3bfa8-0 (option A, with the ADR addendum approved); context: turtton/evorch#2030. This is the one stated exception to "verification is unchanged ... for ownership, profile, account, catalog and versions" above, and it applies to case (3) only.

- **Scope.** The boundary is the one defined for case (3): an authorized role-chain member switch after a refusal that the same core process observed (HTTP 429, no model output and no tool call of that request reached the host, and the old session's process tree is gone). The target member may use a different profile **and** a different account than the session that received the 429, even with the same model and generation settings.
- **Old record.** The old profile and account are verified against the launch identity of the session on which the same process observed the 429. This evidence is in memory only. It is not persisted, so it cannot be used after a restart or by another process.
- **Target.** The target profile and account are verified when the new session launches, using the target's own settings and credentials.
- **Copy.** The old transcript copy is discarded and is never resumed across profiles or accounts. The copy checks above apply unchanged.
- **Unchanged.** Ordinary resume across a profile or account change stays refused (`ProfileChanged` and `AccountChanged` are unchanged). All other checks above (ownership, confirmed position, copy, catalog and versions) stay as written.
- **Conversation.** The host summary is built from the canonical host record, so the conversation is sent to the target account's model. This is the same as the configured role-chain fallback.

### Last resort for the implemented restart cases (2026-12-24)

**Approval.** The user approved this principle in `question-c9e4574f9890b5ac6c3e0168d4f87569-0`. When the current SDK session cannot be resumed, the host starts a new SDK session from a host-authored summary of the canonical host record, as a last resort. It refuses only for a safety problem: a permission or trust mismatch, a canonical-record/projection mismatch, an old session whose stop is not confirmed, or a run that is busy or already being recovered. Two conditions always hold: the old session's stop is confirmed before the new session starts, and at most one recovery of a run is under way at a time within one core.

This approval satisfies "Adding a case requires user approval" in AGENTS.md **for the implemented items below only**. The case conditions already written in AGENTS.md for cases (2) and (4) still apply. No other case is added.

**Implemented items** (squash commits on `main`; line numbers are at `86cb550b`):

1. **Stop evidence (#2032, `e98ba135`).** Each launch writes `launching` to `runs/<run>/launch.json` (no secrets) before anything is spawned. After a successful launch the tree is written as `recorded`; if no tree could be taken, it is `capture_failed`. A launch that fails, is cancelled or crashes leaves `launching`, which is never evidence. A read-only judgement says whether the recorded tree is gone (`stop.rs`, `LAUNCH_FILE`). The evidence is the tree of the launch that marked last. It is not a permission to recover by itself, and some earlier trees are not in the record (#2032 L1; `stop.rs:5-32`).
2. **Observation-only gate at the recovery entry (#2039, `6daaff03`).** The query `restart_summary_finding` (`client.rs:547`) and the stage each classify the run's state into nine fixed reasons before the slot is taken: `core_stopping`, `deleted`, `ending`, `ended`, `recovering`, `prepared`, `candidate`, `busy`, `retiring` (`hub/recovery_gate.rs`, `word`). A refused entry starts nothing, sends nothing and leaves the record unchanged, and it names the reason (`[recovery_gate: <word>]`). Within one core, at most one recovery of a run is under way at a time; a refusal for any reason starts nothing (`classify`, `hub/recovery_gate.rs`).
3. **Confirmed stop, and Continue (#2043, `3a00d6cf`).** The stage judges the old session's stop just before launch (`client.rs`, stop refusal near line 3043). An unconfirmed stop is refused and held in memory (`[stop_unconfirmed: …]`, or `[stop_unconfirmed_unreadable: …]`; diagnostic `PROVIDER_STOP_UNCONFIRMED`). Nothing is written or sent. Only after the user has verified that the old processes are gone does the user press Continue with an empty composer on the root conversation. That confirms the held refusal once, within this core (`stop/hold.rs`, `grant_continue`; `chat_restore.rs:558-575`). Continue is offered only when the processes have stopped (`tools_waiting.rs:34-50`). The grant holds only while `launch.json` and `binding.json` are byte for byte what the refusal was made on. An unreadable record or a process still running cannot be overridden (`stop_continue.rs:251-281`). A child run stays refused; it is continued from its parent once the old processes have stopped. Holds and grants are not persisted: after a core restart they are dropped, and the run's records stay.
4. **Copy-only divergence after a lone planned or cold restart (#2046, `11702bf8`; extends case (2)).** Applies when the SDK transcript copy is unreadable, lost its tail, has altered content, or differs in opaque blocks, and all of the following hold: the record has no in-flight turn, no awaiting first request and no pending call; the confirmed SDK position is well formed (`Binding::sdk_position_well_formed`, `store.rs:213`); and exactly one user message after the confirmed position is accepted by the projection (`one_unsent_input`, `client.rs:3860`). Recorded as `copy_unreadable`, `copy_tail_missing`, `copy_content_altered` or `copy_opaque_mismatch` (`CopyFault`, `sdk_boundary.rs:208`), with `+catalog_changed` when an unproven catalog change stands beside it (`restart_copy_finding`, `client.rs:3827`). Nothing of the untrusted copy reaches the new session. Still refused under this item: a copy longer than the confirmed position (`TailAppended`); a copy fault beside another version; any other difference (account, profile, settings, session, home, holder); zero or two-plus unsent inputs; unactivated restores; `Restored` evidence; requests with no restart. Seals and completed batches keep their existing case (2) rules.
5. **Unknown outcome (#2051, `e7be4247`).** A request whose outcome is unknown after its first write becomes a non-fallback-eligible error tagged `[sdk_outcome_unknown: turn|results|release|first_request]` (`unknown_outcome.rs:12`). It is never resent and never offered to another member. It adds no host-summary case.
6. **Case (4), restored catalog change (#1977, `14b6e9dd`).** Unchanged. Its "beside one finding" form now also accepts the item 4 findings above, after a planned or cold restart only.

**Preconditions.**
- **Single core (ADR 0045).** One core per configuration directory. Exclusion across processes relies on this (#2032 L3; #2039). Known exception: cores with different configuration directories that share one state base never own the same run, barring a run-dir digest collision (#2032 L3; #2039). That separate configuration directories do not own the same run is an operating precondition, not a guarantee. The C (#2043) and D (#2046) PR bodies do not repeat this exception.
- **Stop-evidence build.** The stop evidence is meaningful only if every launch since the last write of `launch.json` ran on a build that writes it. Builds before #2032 neither read nor write the file (#2032 L2, L5; `stop.rs:26-32`). This does not change the summary rules for a different or unknown build, which stay as this ADR states.
- **Limits.** In-core races that the gate cannot see (for example an end that starts and finishes between classification and take) are out of scope (#2039). A core that judges from another PID namespace must not use the stop evidence to permit stopping the run (#2032 L7).

**Not yet covered.** No dates are promised. These items keep their current handling; nothing above changes them.
- **B**: a failed adopt after the restart-summary commit. The intended behaviour is the interruption rule in the 2026-12-22 subsection (the run ends once, with a visible reason). Not yet covered.
- **E**: re-entry after a core restart. A run whose summary was refused for its stop is an unactivated restore with no planned or cold fact, so Continue cannot re-enter it for the sealed, completed-batch or copy cases (#2043 known gap; #2046 "deferred (E scope, not scheduled)"). Not yet covered.
- **F**: not covered. (The source texts this section was checked against do not define F further.)
- **G**: first-request-unknown handling. A first SDK request of unknown outcome with no confirmed SDK answer yet can still be continued on a fresh session by a later Continue (#2051 gap G1). Eligible finished roots are now covered by case (5); G remains open elsewhere.

**Record.** The record is the one described in the 2026-12-22 subsection (reasons, finding, checkpoint, old and new session IDs, builds, catalog digests), shown as a diagnostic notice that never becomes model input.

The verbatim copy of the AGENTS.md bullet under "Moved from AGENTS.md" above is the text as of 2026-12-18 and is kept as a record. From this date, AGENTS.md's enumeration and this subsection apply.

### Added case (5): a finished run continued by a new input (2026-12-24)

**Approval.** The user approved adding this case in the lane brief of main thread `dbedaa58-5df4-45be-9d6a-8db9cd74261c`, as required by "Adding a case requires user approval" in AGENTS.md. The user approved the item-3 (R9) scope in `question-405b0905eecda5c50cbf6aa24d2dd341-2` and approved including an answer that arrived but was discarded before adoption in `question-c5eabc018b83cebad949c79596ef4582-0`. Its scope was narrowed by lead decision `qgroup-5602bef4f59d88714a1ad16f85b2bce0` (a root run's human message only) and by user decision `question-54b536ae5e3db3ed0a9c7cdb03e77e29-0` (Continue as the grant when stop evidence is missing). It is implemented in PR #2052 (squash commit `a1f25af5`). The "Last resort" subsection above applies to it: the old session's stop is confirmed before the new session starts, and at most one recovery of a run is under way at a time within one core. The copy checks do not apply, because no transcript copy is resumed. The explicit one-time redo of an interrupted continuation was approved in `question-405b0905eecda5c50cbf6aa24d2dd341-3`. The two-press behavior for crashes both before and after checkpoint commit was settled in `question-166f5a1cd07a5677a75cc60889be03f4-0` and `question-25122e5b88cc59bf88c99355ddaea481-0` (PR #2071).

**Rule.** AGENTS.md's case (5). A thread's root run that had finished (Done, Error including budget and turn failures, or Stopped) after the SDK backend answered it or before any answer to its first SDK request was adopted into its history, and whose SDK session record ended with it, continues in place (same run ID) in a new SDK session from one host-summary boundary. It continues when its user sends a message, or when Continue (empty composer) on the root confirms the stop that refused such a message. A human message enters, and so does a lane root's qualifying lane input: a lead instruction (supplement or brief revision) or an answer to the lane root's own question by its lead, or by the user after the lead explicitly handed it to them (`route_to_user`) (user approval `question-405b0905eecda5c50cbf6aa24d2dd341-0`, lead decision `question-94f56fee564fad17f7fa3c264f8a299f-0`). Continue with an empty composer on the root may confirm the stop that refused either input. Automatic notices, nudges, reminders and harness notices alone, parent sends, child runs and other questions do not qualify for a root. A lane input wakes only a lane root the SDK backend answered; it does not wake one with no adopted answer to its first SDK request, or one holding a `Staged` mark. A finished child also qualifies under the separate parent-send rule below.

A finished root with no adopted first SDK answer (none arrived, or one was discarded before adoption), no assistant message or tool result, no checkpoint, no SDK session record and no proof that the request was unsent may be continued this way at most once. While its end is being released, it is refused and judged again afterwards. The new session receives the first input once, unchanged, and all subsequent inputs unchanged and in order in a non-empty checkpoint, with one notice marking all inputs as possibly already handled. The boundary records `last_request_unknown`. No input is replaced by a reference; a request that does not fit the context window is refused without sending.

**Unanswered first request (R9).** A started continuation of a root with no adopted answer to its first SDK request is eligible for the one explicit redo only while its history holds no checkpoint. The redo retains the unanswered-first-request summary shape and marks the input as a possible duplicate. If the host already committed the continuation's checkpoint, the existing first-request gate remains in force. A message or the first Continue after a crash explains that the continuation cannot be redone, without launching a session, creating a summary, sending model input or changing the continuation mark or checkpoints. A subsequent Continue remains refused. Broader recovery is tracked in #2085.

**Child runs (#2070).** A finished child whose SDK session ended with it continues in place under its live direct parent's current authority, only on that parent's explicit `send` or `send_message`. The send proves the parent's current execution by its publication token, checked before the mark and again under the admission locks; a send without it (the public API, an older execution) is refused as before. A saved cancelled child, a paused one and one whose end is still under way are refused before the mark. A retained session still follows the existing same-session path. The synchronous stop check grants no permission: the provider stage judges the stop again. An unconfirmed stop refuses the send with a reason and guidance to send again; a child has no Continue grant. The formatted parent message is the accepted input. Automatic notices, grandchild reports and forwarded answers cannot start this boundary.

A failed or interrupted step after the mark, even a failed write of the mark itself, can leave the pending mark; the next send re-reads what was recorded and takes the mark up, or, when the admission had committed and the snapshot remains consumed, refuses the consumed snapshot explicitly. Nothing is resent automatically, an admission whose outcome is unknown is never assumed uncommitted, and the mark permits no other launch or summary of the run.

**Stop confirmation.** The stage judges the stop of the run's last recorded launch by its `launch.json` (`stop.rs`, `LAUNCH_FILE`). Terminal reclaim keeps `launch.json` only as a regular file; a run directory that is itself a symlink has only the link removed (`store.rs`, `reclaim`). A root run without stop evidence is refused with guidance to press Continue on the root; that guidance and the Continue grant are for a root only, and a child has no Continue grant. The Continue grant (`grant_continue`, `stop/hold.rs`) delivers the refused message once: it holds only while the refusal number is the same, the grant is not spent, and `launch.json` and `binding.json` are the same records the refusal was made on (the identity rule of item 3 above). No confirmation is automatic.

**Durable mark (the boundary record).** The boundary record is the `finished` mark in the run's `intent.json` (`FinishedMark`, `FinishedStage::Pending` then `Staged`, `intent.rs`). `Pending` is written durably after every refusal that can be decided before the write, and before the host records the message. `Staged` replaces it before launch. The mark is removed when the new session takes the run over (`finished_took_over`). Every other reader fails closed on the mark (`finished_refusal`). Observers are read-only and check the requested run ID. Known gap: an old build's `stage_candidate` (summary = None) does not read the intent, so it does not see the mark. For a lane input, restore reserves `Pending` with an empty digest unless the run already holds its own `Pending`, which is kept. The mark is completed with the received input only after the lane receipt and snapshot commit. A `Staged` mark belonging to the run, without `redo_of` and without a session record, admits one explicit redo by the user's non-deferred Continue with an empty composer on the root; a child run is never redone. Restore verifies the human input receipt, position and digest, the completion point and the checkpoint. Before summarizing, the host verifies the exact message counts and digests of the visible history, excluding System, against the mark's `IntentKey`: before the checkpoint and, if committed, after it. The digest of the same mark bytes is carried from restore through verification to stage. Inside the recovery gate and slot, stage rechecks that evidence, the absence of a session record and the stop of the old processes before replacing `Staged` directly with `Staged` carrying `redo_of`. A refusal leaves the mark unchanged. An unarmed candidate's guard restores the original mark; once armed, a surviving redo mark is refused permanently. Only `Staged` may carry `redo_of`. The optional field retains intent format 2; older builds read it as `Staged` and refuse it.

**Continue correlation.** The accepted input is recorded in the mark as the host's prompt ID, its position (messages before it, System excluded) and the digest of its text (`AcceptedInput`, `finished.rs`). The continuation checks the prompt ID, position and digest against the host's record (`chat_restore/finished.rs`, `sdk_finished.rs`). The grant result is the refusal number returned by `grant_continue`; a refused or unconfirmed grant starts nothing. A lane input is checked against its Delivered `lane-notification:` receipt (run, destination and provenance), position and digest. An empty-digest reservation cannot authorize Continue.

**Summary and carried input.** The summary covers the history up to the last point the host can prove a turn complete (the saved `completed_turn_end`; "Done" alone is not proof). Every input (user messages and received lane inputs) since then is quoted in order and marked as possibly already handled, except the input after the last assistant reply, which is sent unchanged as the current input. Calls since then are recorded with their result kind and offset (`CallRecord`, `compaction/sdk_projection.rs`). `max_summary_bytes` bounds only the optional parts of the summary body (how far the latest batch's result excerpts grow, older progress, and calls before that point); the required parts (the latest batch's identity rows, the fold row of older progress) and the working-memory attachment are always kept, and neither the carried input nor the record of the calls since that point is bounded by it: every such call is recorded, not only the newest 24. Before the boundary is committed the host estimates the new session's first request (`estimate_tokens` with the tool catalog; a lenient estimate). When it reaches the compaction threshold of the resolved context window, each earlier input text whose provenance is not native (a host notice) is replaced by a reference to its own record (`history_read` offset and size); images and human input stay as they are. A summary that still does not fit the window is refused while the mark is still Pending, and nothing is truncated or sent (`sdk_finished.rs`, `does_not_fit`). A context-overflow error the provider reports after the boundary is not answered by a second, smaller summary. For a committed checkpoint of the interrupted boundary, compaction sets aside only that latest checkpoint on its working copy. It restores the checkpoint immediately before the new checkpoint; the saved history and the interrupted checkpoint are retained. A redo always records `last_request_unknown` and marks the input as a possible duplicate.

**Unknown last request.** When the host cannot prove that the run's last request was settled, the finding is `last_request_unknown` (`client.rs`; `sdk_finished::last_request_unknown`). The new session's input and the boundary record then mark the input as a possible duplicate. Nothing is re-sent or re-dispatched automatically.

**Refusals.** Each refusal is per run, with a reason, and nothing is sent: lane deliveries without a qualifying new input (including receipt-only recovery), parent sends and child runs outside the rule above, automatic notifications, other forwarded answers, other questions, a resume that was not confirmed, a new run that inherits the history, a run with no adopted first SDK answer whose history holds a checkpoint, a run whose adopted first SDK answer is not in its saved history. A lane input that is not received refuses with a fixed reason distinct from a refusal after receipt. Lane reports carry fixed reasons rather than raw runtime errors. A finished lane root holding its own pending continuation with a proven received lane input and an outstanding presentation waits for explicit input: empty delivery scans and lane claims refused solely for lacking a qualifying input do not count as recovery failures. Existing suppression remains in force. No message, ordinary resume, deferred Continue or other delivery authorizes a redo. Inconsistent evidence, an unverified history or an unconfirmed stop refuses the redo without changing the mark. A surviving `Staged` mark with `redo_of` is never redone. When a crash leaves the run in Checkpoint, before or after commit, the first Continue starts no session or summary and sends nothing. It ends in Error with guidance to press Continue once more. An already finished record needs only the explicit Continue.

**Record.** The transition reasons are `finished` and `compaction`, joined as `finished+compaction` (`sdk_boundary.rs`, `BoundaryFact::Finished`, `FinishedFact`). The finding `last_request_unknown` is added when the host could not prove the last request settled. The reasons and the finding are shown to the lead and the user in a diagnostic notice that never becomes model input.

**Cache.** One history-replacement boundary (`finished+compaction`). System, tools and the catalog are unchanged. Later turns reuse the prefix of the new session.

**Tests.**
- `crates/runtime/tests/claude_agent_sdk_summary/finished_continuation.rs`: E2E with the pinned SDK and the input-derived mock cache. Stopped, Done and Error roots continue with the full cache gate on every continuation. A refused message is delivered once after Continue. A Pending mark is taken up by the next message. A second Continue changes nothing.
- `claude_agent_sdk_summary/finished_redo.rs`: pre-commit interruption, one- and two-press recovery, stop refusal, concurrent Continue, permanent refusal after an interrupted redo, and inconsistent history.
- `claude_agent_sdk_restart/finished_commit.rs`: post-commit two-press recovery, retention of the interrupted checkpoint, refusal of a mismatched checkpoint ID or changed hidden input, and independent SDK cache-contract verification.
- `claude_agent_sdk_recovery_gate/finished.rs` and the provider and runtime unit tests: evidence rechecks, stop ordering, exact history verification, guard rollback, durable one-time refusal and format compatibility.
- Unanswered first request (R9): pre-commit redo success (`finished_redo.rs`, `an_unanswered_first_request_interrupted_before_the_commit_is_redone_once`) and post-commit permanent refusal (`finished_commit.rs`, `a_committed_continuation_of_an_unanswered_first_request_says_it_cannot_be_redone`).
- `crates/runtime/tests/claude_agent_sdk_summary/finished_lane.rs`: pinned SDK E2E coverage of qualifying lane inputs, stop refusal and Continue, delayed redelivery, restart, claim expiry and replacement, destination moves, close, and post-boundary cache reuse.
- `crates/runtime/tests/claude_agent_sdk_recovery_gate/finished.rs`, `racing_stages_of_a_finished_run_launch_exactly_one`: racing stages of a finished run launch exactly one session.
- Unit tests: `crates/providers/src/provider/claude_agent_sdk/intent/tests.rs`, `crates/providers/src/provider/claude_agent_sdk/finished/tests.rs` and `crates/runtime/src/sdk_finished/tests.rs`.

## Pin update and bounded live check (2026-12-24, PR #2023)

PR #2023 updated the pin to Claude Agent SDK **0.3.355** / Claude Code **2.1.355** and was squash-merged as `ee453cf17002dfbd4d56e7e2f170fb5d8fdd0a2f`.

User-approved measurement changes: output cap **128 → 1024** and fixture `sdk-stage2-fixture-2` (`question-88defa8aebaff208643b538f3e430011-2`); live model `claude-sonnet-5-6` (`question-a758de0d3d315aa8336c2067f4602335-0`). Since 2.1.355 ships bytecode only, the user approved behavioral substitution for the static G1 re-read (`question-0150caf5227416e79d2d82774face70b-0`). The live check added third-turn A3/B3 criteria: `reaches_previous_line` and `reads_past_first_entry`.

**Authorized live result** (`question-7db7e84cf8bd976ff51698d57d380293-2`):

1. Attempt 1: `Stopped(QuotaWarning)` after A1; seven-day utilization **0.83**.
2. Attempt 2 (`quota_warning=record`, `question-d85a335d948dfae49ff8635a199d85d4-0`): `Stopped(Unjudgeable)`; A1 read **3036** from the prior attempt's cache, against total input **3038**.
3. Attempt 3 after **≥2h** (`question-91273450b2e26c0f847ff2ed102abef6-0`): `Completed/pass`. T1/T2 totals were **3038/3071** in both sessions; A2/B2 read **3036 ≥ 3006**; A3/B3 read **3067**, with `reaches_previous_line=true`, `reads_past_first_entry=true`, and `short_by_previous=0`. Outputs were **≤57/1024**. Two quota warnings were recorded at seven-day utilization **0.88**.
