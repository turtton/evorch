# tool の遅延読み込み：既存会話への MCP 追加と、再起動時の builtin 更新

状態: 案 0 を採用（ユーザー決定）

## 決定

- 案 0 を採用し、B は現状を維持する。案 2 と provider 独自の方式は実装しない。
- §7 の 2〜5 は回答不要となった。
- §6「A の現行基準：新しい子への委譲」の回帰テストは別 PR で扱う。

> toolの遅延読み込みって対応してる？これうまく使えば既存threadのcacheを壊さずに後から追加したMCPに対応したり、coreを再起動して新たに実装されたtoolを反映したりできないのかな？

**設計案。二つの用途で答えが異なる。**

- **A：既存 thread で後から追加した MCP を使う。** **新しい子 run に委譲できるなら、現状で対応できる。** たとえば operator が MCP server を追加・承認した後に、Orchestrator が Worker へ委譲すると、新しい Worker run はその時点の設定から discovery し、Worker に公開された tool を使える（承認は GUI でのユーザー操作: `docs/mcp.md:373-378`）。親 run の tool 定義・既送の入力 prefix・affinity key は変わらず、親に cache boundary は生じない。未対応なのは、**追加前に始まった run 自身がその tool を直接呼ぶ必要がある場合**である。たとえば server の `roles` に含まれる root が自分で呼びたい場合や、作業中の子 run が同じ会話のまま呼びたい場合が該当する。これが必要なら、**固定の「MCP を検索する」「検索した MCP を呼ぶ」の二つを builtin として提示する案**を推奨する。追加した MCP の定義は検索結果として会話末尾にだけ渡す。入口を提示済みなら、MCP を追加するたびに cache boundary を通る必要はない。
- **B：core 再起動後に新しい builtin を使う。** **反映するだけなら遅延読み込みは不要。** 新 build でその run に見える tool 定義・順序が変われば、復元後の最初の request で一度だけ tools-only boundary を通り、次のターンから新しい prefix を再利用する。A の入口二つを出荷するときもこの規則が適用される。対象 role の旧会話だけ導入時の再読込を免れるわけではない。

B は現状を維持する。A も、新しい子への委譲または独立した fresh run への移行で足りるなら現状を維持する。provider-native の遅延読み込みは、主に**既知の大きな tool 一覧がモデルの文脈を占める問題**に対する選択肢であり、A の前提作業にはしない。以下の provider 仕様と evorch の実装上の根拠は区別する。本案の実装・実 API での動作確認は行っていない。

## 1. 何が固定されているか

**catalog** は provider に提示する順序付きの tool 定義列、**discovery** は evorch が MCP server に接続して tool 一覧を取得する処理を指す。provider が定義をモデルに読み込ませる時期と、evorch が server を承認・接続して run で使えるようにする時期は別である。tool 一覧を固定する単位は thread 全体ではなく、個々の run である。

| 場面 | 現行挙動 | cache 上の意味 |
|---|---|---|
| 同じ run の実行中、または Waiting からの次ターン | 設定保存、承認、server の list-change 通知では、開始時の一覧は増えない。承認を取り消した tool は一覧に残るが、呼び出しは拒否される。 | 通常ターン。boundary はないが、その run 自身は後追加の MCP を直接呼べない。 |
| 履歴を復元しない新規 run（fresh run） | `prepare_new_run` が現 project の設定から role・承認等に合う server を discovery し、成功した分を `FrozenMcpSnapshot` にする。benchmark はこの準備をしない。 | 新しい入力の基準を作る。古い会話の cache を引き継ぐ方法ではない。 |
| **追加・承認後、同じ thread で新しい子 run に委譲** | background は `RunContinuation::Fresh`、同期は `RunContinuation::Awaited` で、どちらも復元状態を持たず、自分の role で `prepare_new_run` に進む。親の snapshot を継がず、自分の role で discovery する。server の `roles` の既定は `["worker"]` なので、通常の Orchestrator → Worker 委譲では、準備に成功すれば新しい Worker が呼べる。追加前から動いている親や子の一覧は増えない。 | 子は自分の catalog で開始する。親の wire は委譲や結果など通常の末尾追加だけで、既送 prefix・tool 定義と順序・affinity は不変。子に作業を任せるために親の cache boundary を通る必要はない。 |
| 既存会話の再開・復元 | `is_restored` または `history_only`（`RunContinuation::Resume` を含む）では保存 MCP snapshot を登録する。復元だけでは設定・資格情報を読まず、接続しない。保存済み tool を初めて呼ぶ際には再検査・接続し得る。 | 再開しても snapshot にない MCP は現れない。「同じ thread に次のメッセージを送る」と fresh run の準備は別。 |
| 新 build での復元 | builtin は旧 catalog の丸ごと再生ではない。現 executor の定義に保存済み description を投影し、role の policy、機能の利用可否等で絞り込む。MCP の復元元は引き続き保存 snapshot。 | 新 builtin が可視で effective catalog が変われば一度の tools-only boundary。新 build でも定義列が同じなら boundary はない。 |

実装は `crates/runtime/src/agent_loop.rs:786-795,860-911`、`crates/runtime/src/agent_loop/mcp_setup.rs:84-117`、`crates/runtime/src/mcp/service.rs:753-885`、role による順序を保った絞り込みは `crates/runtime/src/policy.rs:219-224`。MCP の利用者向け契約は `docs/mcp.md:535-581`。少なくとも公式 OpenAI と Codex の affinity key は run ID 由来であり、thread ID の一致だけで異なる run 間の cache hit は約束しない（`crates/providers/src/provider/openai.rs:105-120`、`crates/providers/src/provider/codex/client.rs:366-378`）。

**委譲の行はコードからの帰結である。** background は `delegate_background_as_child` → `spawn_reserved_child` → `spawn_reserved` を通り、親 ID を付けて `RunContinuation::Fresh` を渡す（`crates/runtime/src/runtime.rs:1449-1461,1499-1516,1526-1538`）。同期の `delegate` は `background` が既定で false であり（`crates/runtime/src/meta/delegation.rs:16-17`）、`delegate_awaited_child` を経て `RunContinuation::Awaited` を渡す（`crates/runtime/src/meta/delegation.rs:287-303`、`crates/runtime/src/runtime/completion_relay.rs:41-57`）。両 continuation は復元状態を持たない（`crates/runtime/src/runtime.rs:1981-1992`）。run 準備では復元済みでないものは `prepare_new_run` を選ぶ（`crates/runtime/src/agent_loop.rs:786-795`、`crates/runtime/src/agent_loop/mcp_setup.rs:84-97`）。`crates/runtime/tests/mcp_cache_e2e.rs:169-250` には既存 run の wire は変わらず fresh run にだけ tool が増えるテストがあるが、委譲のシナリオはない。「設定変更後に作った子 run だけが新 tool を持ち、親の wire の既送部分は不変」を直接検証する既存テストは見つけていない。

### 再起動時の boundary を MCP 更新には使わない

`AGENTS.md` の「Cache correctness gate」が守るものは、実 provider の課金上の hit 率ではなく、**evorch が再利用可能な入力を壊さないこと**である。通常ターンでは既送の会話・ToolResult、system/instructions、model/settings、tool の定義・順序、affinity key を保つ。検索結果も初回返却時にサイズを制限し、必要なら artifact を参照させる。後から古い結果を現在の一覧で作り直さない。

- **Planned handoff:** 異なる build による effective tool 定義・順序の変化が根拠となる。旧新 build と catalog/effective fingerprint を記録し、検証した一回だけを消費する。比較器は外部 tool の定義・配置の差、既存 builtin の設定起因の可視性変更、非 tool context の差を拒否する。同 build または effective 列不変なら boundary はない（`crates/storage/src/recovery/restart/tools.rs:53-134`、`crates/runtime/src/runtime/restart_handoff.rs:700-790`）。
- **Non-handoff restart:** build 更新後は復元を拒まず、**現 build の effective catalog で続行する**。前回送った catalog と異なれば、次の一回が tools-only boundary になる。`crates/evorch-core/tests/startup_recovery.rs:1035-1091` は、旧 request → `inspect_artifact` が一つ増えた復元 request → 新 prefix を保つ次ターンを wire で検証している。archive wake の fingerprint ログは診断であって boundary の認可・消費処理ではない（`crates/runtime/src/quiesce/recovery.rs:228-255`）。
- **どちらも履歴置換ではない。** 既送会話、ToolResult、affinity その他の非 tool 入力は保つ。再起動に MCP の再 discovery、権限変更、provider mode 切替を相乗りさせない。成功した compaction や role-chain model switch の履歴置換も、tool 一覧を取り替えるためには使わない。

「operator が一度だけ boundary を払って同じ会話の MCP 一覧を更新する」は、build 由来でない新しい boundary を必要とするため、選択肢から除外する。

## 2. Provider ごとの可否

「公開 API 仕様にある」「その認証・endpoint・モデルで使える」「evorch が送受信・保存・再生できる」を分ける。現行の共通 `ToolSpec` は `name / description / input_schema`、`ToolResultContent` は `Text / Image` である（`crates/providers/src/message.rs:175-192,249-257`）。通常の function calling 対応は native な遅延読み込み対応を意味しない。

| 接続経路 | 確認できたこと | 設計での扱い |
|---|---|---|
| **Anthropic Messages / API key** | [Tool search](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool) は、対応モデルで regex/BM25 の server tool と `defer_loading`、または client 検索結果中の `tool_reference` をサポートする。現変換は名前順に並べ、最後の tool に `cache_control` を付ける（`crates/providers/src/wire/anthropic/convert.rs:68-90`）。 | 既知 catalog の文脈削減の候補。対応モデル表を確認し、breakpoint は非 deferred tool に固定する。 |
| **Claude サブスクリプション / OAuth** | Messages 系でも OAuth 専用の request 整形、tool 名の prefix・hash、cache TTL、beta header がある（`crates/providers/src/provider/claude/mod.rs:46-58,272-305`、`docs/providers.md:42-73`）。 | この経路での利用条件・必要 header・参照名の往復は**未確認**。Claude Code 自身の機能から推定せず、native は有効にしない。 |
| **OpenAI 公式 Responses / API key** | [Tool search](https://developers.openai.com/api/docs/guides/tools-tool-search) は `gpt-5.4` 以降の対応モデルに hosted / client-executed の両方式を記載する。evorch の `openai` は `/responses` を使用し、通常の定義を名前順に変換する（`crates/providers/src/provider/openai.rs:73-79,105-120`、`crates/providers/src/wire/responses/mod.rs:535-549`）。 | hosted は既知 catalog 向け。client 実行は**当初の `tools` にない定義**も返せる。検索を経ず `additional_tools` 項目を置く変種は §3 で別に扱う。 |
| **Codex / ChatGPT ログイン** | 公開 API とは異なる `/backend-api/codex/responses`。通常 dialect と Lite があり、Lite は非空の tool 一覧を top-level `tools` ではなく **`input[0]` の `additional_tools`** として送る。ID も定義から決まる（`crates/providers/src/provider/codex/client.rs:131-143`、`crates/providers/src/wire/responses/mod.rs:283-303,535-579`）。 | サブスク backend の native search と末尾項目への対応は**未確認**。既存の Lite 先頭項目は位置・内容・ID を含めて prefix であり、動的 catalog に作り直さない。 |
| **OpenAI Chat Completions / `openai_compatible`** | [Chat Completions API](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create) に Responses 相当の native search は調査範囲で確認できない。evorch の互換経路は任意の base URL に Chat Completions wire を送る（`crates/providers/src/wire/openai/request.rs:19-30`、`crates/providers/src/provider/openai_compatible.rs:25-55,66-90`）。 | 通常の function calling による固定入口が候補。モデル名や「OpenAI 互換」だけで Responses の拡張を送らない。個別 gateway の拡張は未確認。 |
| **Cursor** | evorch は native Connect を使う。`request.tools` は conversation key の材料であり、定義は protocol context に載る（`crates/providers/src/provider/cursor/history.rs:44-51,65-90`）。 | 同等の動的定義を登録できる仕様は**未確認**。固定入口についても Connect の定義列と会話 identity を検証する。 |
| **Gemini** | [Function calling](https://ai.google.dev/gemini-api/docs/function-calling) はあるが、同等の native search は調査範囲で**未確認**。evorch に Gemini 専用 adapter はない（`crates/providers/src/provider/mod.rs:3-16`、`crates/model/src/types.rs:48-62`）。 | 本件で adapter は追加しない。互換 gateway の結果を Gemini native 対応とは数えない。 |

**Anthropic で減るのはモデルの文脈であって、全定義の転送ではない。** Deferred 定義は system prefix から外れ、会話中の `tool_reference` の位置で展開される。一方、参照され得る定義を含む**完全な `tools` 配列を毎回送る**必要がある。client 独自検索でも参照先は top-level `tools` に必要である。既知の定義の発見は、後続 request の配列に未知の定義を足す保証ではない。後者は仮に特定モデルで hit しても evorch の通常ターンの契約に使えない。`defer_loading: true` と `cache_control` は同一 tool に置けない（[Tool use with prompt caching](https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-use-with-prompt-caching)）。[client 検索の cookbook](https://platform.claude.com/cookbook/tool-use-tool-search-with-embeddings) の beta header が現在も各経路で必須かは未確認。

**OpenAI Responses の client 検索は、先頭に全候補を必要としない。** 最初から client `tool_search` を宣言し、`tool_search_call` と同じ `call_id` の `tool_search_output.tools` に許可済みの定義を載せる。その後の `function_call` を evorch が処理できれば、後追加の関数をモデルが名前で呼べる。既送の output から定義を消すと、その位置以降の cache を壊す。失効は履歴編集でなく実行拒否で扱う。

## 3. 選択肢

| 案 | 解決する範囲 | コスト・制限 |
|---|---|---|
| **0　現状維持** | A は、追加・承認後に同じ thread で対象 role の新しい子 run に委譲するか、独立した fresh run で対応する。B は現行 restart で対応する。 | 追加の入口・検索往復は不要。委譲なら親の長い会話と cache を保ったまま、子から結果を受け取れる。ただし呼ぶのは新しい子であり、追加前から動く親や子の run 自身が直接呼べるようにはならない。 |
| **1a　native search、固定 catalog** | Anthropic server search または OpenAI hosted search で、既知 tool の定義を必要時にモデルに見せる。未知の MCP を run に採用する仕組みではない。 | 既知 catalog の送信は残るが、未使用 schema の文脈占有は減り得る。Responses の単独 deferred function では名前・説明まで隠れるわけではない。B の boundary は消えない。 |
| **1b　公式 Responses の client 検索** | 固定した検索入口から、後追加の定義を検索結果として末尾に宣言する。evorch 側の MCP 採用・認可も加えれば A に対応できる。 | 初期 catalog を小さくでき、発見後は型付きの関数として呼べる。検索往復、call/output/namespace の相関、stream・永続履歴・復元の実装が要る。 |
| **1b の変種　末尾の `additional_tools`** | 検索を介さず、必要な時点で型付き定義を入力末尾に置く候補。検索入口のなかった旧会話への A、純追加に限った B には別の答えになり得る。 | 公開ガイドに記述はあるが、対象経路の成立条件と evorch の再生は未確認。B に使うには現行の復元動作とも異なる仕組みが要る。**保留**（下記）。 |
| **2　provider 非依存の固定検索＋呼び出し** | 固定入口の背後で明示採用した MCP を検索・実行する。モデルが呼ぶ名前は常に入口の名前。 | provider 専用 block は不要。対象 role の全 request に二定義が乗り、初回使用に通常一往復増え、検索で返した schema は以降の履歴に残る。出荷時には旧会話ごとに一度の再読込もある。 |

**推奨は「0 を基準に、追加前から動く run 自身による直接呼び出しが必要なら 2」**。案 2 の初版は既存の builtin・MCP を eager のまま残し、後追加分だけを入口の背後に置く。開始時の catalog は軽くならないが、今まで一回で呼べた tool に検索を強いない。課題が多数の既知 schema による文脈圧迫なら 1a、公式 Responses に限って発見後の型付き呼び出しを重視するなら 1b を比較する。

### `additional_tools` の末尾追記を保留する理由

1. **仕様と実績を分ける。** 末尾追記の根拠として確認できているのは、[公開ガイド](https://developers.openai.com/api/docs/guides/tools-tool-search) の “Add tools at a specific point in the input” の記述である。`role: developer` の `additional_tools` 入力項目を使い、通常の検索フローの外で、会話の特定位置から tool を利用可能にする。evorch が Codex Lite で同じ項目型を**先頭に**送っているのは、サブスク backend が**先頭以外にも**受け付ける証拠ではない。
2. **旧会話に追加できる条件が未確認。** この単独項目にも事前の `tool_search` 宣言が必要か、tool search と同じモデル世代の制限があるか、Codex backend が途中・末尾を受理するか、Lite 以外の dialect でどう扱われるかは未確認。宣言不要で末尾から型付き関数を呼べるなら、A では入口のない会話にも定義を足せる可能性がある。MCP の採用・実行認可は依然 evorch の責務である。
3. **受理されるだけでは足りない。** evorch には tool 呼び出しの結果とは別の構造化履歴項目が要る。追加位置、内容、必要な ID を保存し、通常ターン・復元では同じ位置に再生する。成功した compaction の後には、以降の呼び出しに必要な宣言を保存した定義から新しい履歴へ再注入し、その prefix を次ターンから保てることも必要である。現在の catalog から毎回生成したり、再注入用に別の履歴置換を認めたりはしない。
4. **B の代替にはしない。** 旧 catalog を据え置いて新 builtin だけを末尾に足すには、復元時に現 build の effective catalog を作り直す動作を変える必要がある。追記だけでは削除・変更された builtin の旧定義を取り消せず、一般の build 更新を表せない。本案では B の契約・実装を変えない。

主利用経路が公式 Responses または Codex で、この変種を比較に残すなら、**最初の作業は対象の認証・モデル・dialect ごとの小さな実 API 確認**とする。既送入力を保ち、検索入口なしで副作用のない関数一つを末尾に追加し、受理、型付き呼び出し、次 request での同位置再送を確認する。必要なら事前宣言ありを対照にする。一経路の成功を他経路の根拠にせず、確認前に adapter や保存形式を変更しない。

## 4. 固定入口案のインターフェースと境界

### 入口の可視性と出荷コスト

`search_mcp_tools(query)` と `call_mcp_tool(ref, arguments_json)`（仮名）を builtin とする。**入口の可視性は build と role だけで決める。** 対象 role の集合は出荷時に固定し、その role には、MCP がゼロでも、project で MCP を無効にしていても、全 request で同じ二定義を出す。可変の project 設定、承認、接続状態は検索・呼び出しの可否に反映し、入口を出し入れする条件にはしない。現在の server 名や件数を説明・引数の enum・system prompt に埋め込まない。

| いつ | 入口による差分 |
|---|---|
| 新 build で fresh run を開始 | 最初から二定義を含む catalog が基準。追加 boundary はない。 |
| **入口のなかった旧会話を新 build で復元** | **対象 role の全復元会話は、更新後の最初の request で一度 tools-only boundary を通る。** MCP を追加する予定があるかによらない。現 catalog からの再構成と role 絞り込みの帰結で、operator が会話ごとに選ぶ操作ではない。tool 定義は会話より前にあるため、その一回は旧会話全体の再読込として見積もる。次の request は二定義を含む新 prefix を再利用する。対象外 role には入口による差分はない。 |
| 入口を提示済みの会話で MCP を採用・検索・呼び出し・失効、または同じ定義で復元 | 入口も eager な旧定義も変わらない。これらの操作による **追加 boundary はゼロ**。 |

この出荷は `inspect_artifact` の追加と同じ扱いである（§1。tool 更新時に新 baseline を作る記載例は `docs/working-notes.md:7-9`）。旧 build のままの会話へ通常ターンで入口を挿入することはない。**出荷しても対象 role の旧会話だけは boundary を避けたい**という要件には、run ごとに旧可視性を保存・復元する等、現 build の catalog で続行する動作とは異なる仕組みが要る。これは未設計の追加範囲で、案 2 のオプションではない。

### MCP の採用・検索・実行

1. **設定保存・承認と「この run に追加」を分ける。** 推奨は operator が対象 run と新しい server ID を明示すること。対象 run の runtime 制御 task が、進行中のターンには変更を割り込ませず、ターン間で MCP service にその server だけの discovery を依頼する。project・role・enabled・承認 fingerprint を確認し、既存の準備時間・接続数・件数の上限に従う。採用記録の保存が済んだ後のターンから検索可能とし、設定保存・検索・復元だけでは stdio 起動や MCP 接続を始めない。初版は新しい server の追加だけとし、既存 server の定義差し替え・list-change への自動追従は行わない。
2. **追加記録を公開 catalog から分離する。** 記録には server/tool の識別子、実行用の frozen 定義、承認・定義 fingerprint、安定な `ref` を保存する。資格情報や接続自体は保存しない。既存名・参照は付け替えず、衝突、中断、保存失敗時には半登録しない。復元は `restore_snapshot` と同様、記録を読むだけで server に接続しない（`crates/runtime/src/mcp/service.rs:862-885`、`docs/mcp.md:556-558`）。
3. **参照の寿命は会話の正規の継続に合わせる。** 追加記録も保存 MCP snapshot と同じ継続経路で渡す。run ID が変わる `Restored` / `Handoff` でも、引き継いだ履歴中の `ref` が同じ対象に解決される必要がある（`crates/runtime/src/restore.rs:38,140,682`、`crates/runtime/src/runtime/chat_restore.rs:911-922`）。単に同じ thread ID という理由で読み出さず、独立した fresh run や新しく委譲した子 run に親の `ref` や権限を伝播しない。新しい子が同じ server を使えるのは、子自身の fresh discovery と実行時の検査による。復元するのは参照と定義であって、過去の実行許可ではない。
4. **検索は定義を返すが、権限を与えない。** 採用済みかつ現在も対象 role に許された候補に対し、名前・説明の単純一致と安定した順序で `ref`、名前、説明、引数 schema を返す。件数・サイズを制限し、必要なら artifact を参照させ、途中で壊れた schema は返さない。該当なしなら空結果。`ref` は会話の記録を引くキーであり、URL、実行コマンド、持っているだけで実行できる権限ではない。
5. **呼び出しは実 tool として検査する。** `arguments_json` を文字列にするのは、対象ごとに異なる任意の JSON object を一つの固定 schema で運び、入口を provider の strict schema 検査に依存させないためである（Codex Lite の制限例は `crates/providers/src/wire/responses/mod.rs:434-440`）。evorch で JSON object に parse し、対象の**元の** input schema で検証する。wrapper 自体の許可だけで dispatch せず、解決した MCP tool の直接 call と同じ per-call permission・approval・実行 fence・監査・出力制限を通す。別会話の参照、role の対象外、承認失効、定義不一致、不正引数では `tools/call` を行わない。応答が失われ副作用の有無が分からない call は再送しない（`crates/runtime/src/mcp/service.rs:630-672`、`crates/tools/src/mcp/registry.rs:263-305`）。
6. **失効しても過去を編集しない。** 取消し後の検索には出さず、過去の結果を見たモデルが呼び出したら、新しい error ToolResult として拒否を返す。監査では wrapper 名だけでなく対象と拒否理由を示す。既送結果の再生成や、全 tool を eager に戻しての自動 retry はしない。入口は MCP 専用とし、builtin・meta tool の汎用 dispatcher にも、`run_js` の固定 allowlist を広げる経路にもしない（`intents/evorch/decisions/0039-js-code-mode-tool.md:94`）。

## 5. 承認後の作業単位

| 順序・担当範囲 | 変更候補・完了条件 |
|---|---|
| **0　基準測定と採否判断** | まず、新しい子への委譲では足りず、追加前から動く run 自身が直接呼ぶ必要があるかを確認する。比較対象は、**同じ thread で新しい子 run に委譲して結果を受け取る場合**、独立した fresh run に文脈を渡し直す場合、build 更新時に一度だけ既存会話を再読込する場合。最後は費用の物差しであって、A のために boundary を買う案ではない。案 2 を比較するなら、代表的な会話長・request 数・MCP 使用頻度と許容範囲を測定前に記録する。常時二定義、検索往復、履歴に残る schema の wire bytes・入力 tokens は定義と会話例から見積もり、cache read と未キャッシュ入力を分ける。初回の有用な call までの時間・成功率（`arguments_json` の二重エンコード失敗を含む）は小規模な実モデル試行で測る。試行前に provider、モデル、認証経路、dialect、計測条件と許容範囲を記録し、見積もりと実測を混同しない。既存 run 自身の直接呼び出しが必須で、対象 role 全体の常時費用・出荷時の再読込・成功率・遅延が事前の許容範囲に入る場合だけ 2a/2b に進む。それ以外は案 0 とし、`docs/mcp.md`・`docs/providers.md` で新しい子を含む fresh run と既存会話の復元との違いを説明する。案 0 の場合も、同期（`Awaited`）と background（`Fresh`）の両委譲経路で子だけが新 tool を得て親の wire が append-only であることを回帰シナリオで確認する。 |
| **2a　固定入口と呼び出し** | `crates/runtime/src/agent_loop/tool_catalog.rs`、role policy、runtime の tool dispatch を担当。fixture の frozen 定義で参照解決から実行結果・拒否監査までを通す。対象 role で定義が常に固定、対象外 role で不可視、実 tool の検査を wrapper 経由で迂回できないことが完了条件。benchmark run での入口の扱いは未決とし、使えない tool を除外する現行挙動と checkpoint/replay への影響を踏まえて 2a 着手時に決める（§「未合意の提案・未解決の質問」）。replay 時の checkpoint との定義・順序の一致検査は維持する（`crates/runtime/src/agent_loop.rs:786-795,910-918`）。provider wire 型は変更しない。 |
| **2b　明示採用と復元** | `crates/runtime/src/mcp/`、`agent_loop/mcp_setup.rs`、host からの採用操作と run 保存・継続を担当。2a と `ref`・保存記録・エラーの契約を先に合わせれば並行できる。ターン間の採用、保存後の公開、失敗時の非公開、無接続の復元、継続先での再認可までを担当し、入口の catalog 編集は 2a に集約する。 |
| **1　native は別判断** | 1a/1b を選ぶ場合のみ `crates/providers/src/message.rs`、該当 `wire/`、stream・replay・restart snapshot を扱う。末尾 `additional_tools` の変種は §3 の実 API 確認が先。対象 API・認証・モデル・dialect が確認できない経路は開始時から従来方式とし、通常ターンで提示方式を切り替えない。 |

native を選ぶ場合、現 restart fingerprint が記録するのは **adapter 変換前の `ToolSpec` 列**である（`crates/runtime/src/runtime/restart_handoff.rs:770-790`）。`defer_loading`、search tool の種別・版・順序を adapter が都度決定せず、選んだ提示方式を保存し、live と recovery preview で同じ宣言を再構築できることを条件とする。Anthropic server search は `server_tool_use` / `tool_search_tool_result` を原順で replay し、server call にローカル結果を返さない（既存の native block 保持は `crates/providers/src/wire/anthropic/tests/native_blocks.rs:17-94`）。client の `tool_reference`、Responses の `tool_search_call/output`、末尾宣言を採る場合は、それぞれ必要な履歴項目を構造化して保存する。同じ JSON を通常テキストに書いて代用しない。

## 6. Cache 契約テストと受け入れ条件

**実 request から共通 prefix を計算する mock と、捕捉した wire の独立比較を併用する。** 通常ターンは `assert_append_only`、既存の明示境界ではその境界に許された差だけを検査する（`crates/mock-openai/src/server/prompt_cache.rs:1-94`、`crates/mock-openai/src/cache_contract.rs:30-57`）。固定の高い cached-token 数、catalog の hash、モデルが最終的に正しい tool を呼べたことのいずれか単独では合格としない。

| シナリオ | 確認すること |
|---|---|
| **A の現行基準：新しい子への委譲** | §1 のコード上の帰結に対する回帰シナリオ。親と最初の Worker を開始 → server を追加・承認 → 同じ親から二人目の Worker に委譲。新 tool は追加後の Worker の catalog にだけ現れ、そこから呼べる。親の request は親の直前の request に対して append-only で、tools・affinity は不変。子との間の cache hit は要求しない。同期 `Awaited` と background `Fresh` の両経路を対象にする。 |
| **A：空の状態から採用** | 入口あり・MCP なしで開始 → 設定保存・承認 → 明示採用 → 検索 → 呼び出し → 次ターン。明示採用まで対象 server への接続はゼロ。進行中のターンには半登録が見えない。全 request で tool 定義・順序、instructions、settings、affinity は不変で、追加分は会話末尾にだけ現れる。MCP peer の対象 call は一度、次ターンは既送 prefix を再利用する。 |
| **A：失効・失敗・継続** | 追加失敗で既存分が変わらない。検索後の承認取消し、role 除外、再接続時の定義変更、不正 JSON では実 call が届かず、過去の検索結果は不変。復元時の接続はゼロ。正規の継続では run ID が変わっても元の `ref` を再検査して使え、独立した run からは使えない。成功した compaction で検索結果が履歴から消えても、引き続き許可された対象を再検索すれば同じ `ref` で呼べる。従来方式の「fresh だけが更新」テストも残す。 |
| **出荷時と B：planned / non-handoff を別々に** | 旧 build の会話 → 新 build での最初の request → 次ターンを捕捉。案 2 の出荷では、対象 role は MCP を一度も使わなくても二定義が所定の位置に増え、それ以外の列・既送会話・ToolResult・affinity その他は同一。次は新 prefix で append-only かつ入力由来の再利用あり。対象外 role で effective 不変の場合、および同 build・同定義での再起動は最初から append-only。既存の新 builtin 一つの B も維持する。planned では旧新 build/fingerprint、外部列変更の拒否、二度目の消費不可も確認する。 |
| **provider 差** | 固定入口を出す各 wire で検査する。Codex Lite は先頭 `additional_tools` の位置・内容・ID、Cursor は Connect の定義列と会話 identity も対象。native を選んだ経路では Anthropic の全定義再送・非 deferred breakpoint・block 順、Responses client の `call_id` と当初未宣言の定義が現れる output の位置・内容を検査する。末尾宣言を採るなら既存の先頭項目を書き換えず、復元・compaction 後も宣言が使え、その次の prefix を再利用できること。未確認経路には native field を送らない。 |
| **負の対照** | 過去の検索結果の書き換え、tool の並べ替え、Lite 先頭 ID や affinity の変更、restart への MCP 差分の混入が検査に落ちること。compaction／model switch では既存の明示境界だけを認め、その直後の次ターンから新 prefix を保つこと。 |

拡張先は `crates/runtime/tests/mcp_cache_e2e.rs`、`cache_preservation_e2e`、`crates/evorch-core/tests/{planned_exec_cache,startup_recovery}.rs`。`scripts/contract-test-filters.sh:52-101` に載るバイナリを優先し、統合時に `scripts/check-cache-contracts.sh` を通す。mock は実 provider の TTL・課金・hit 率の予測器ではない。token 節約や検索遅延の実測は契約テストと分ける。

## 7. 承認前に決めること

1. **A は、追加・承認後に新しい子へ委譲するだけでは足りないか。** 既存 thread の親が結果を受け取れればよい場合も、独立した fresh run へ移れる場合も案 0。server の `roles` に含まれる root が自分で呼ぶ必要がある、または長く続いている子 run が同じ会話のまま直接呼ぶ必要があるなら、案 2 を検討する。出荷すると対象 role の旧会話は復元後の最初の request で必ず一度 tools-only boundary を通る。この導入コストを受け入れるか。旧会話だけ避ける仕組みは未設計で、現案のままでは満たせない。
2. **既存 run 自身に直接呼び出しが必要なのはどの role か。** 新しい Worker への委譲で足りることは、Orchestrator にも入口を出す理由にはならない。逆に、長く続く Worker 自身に途中追加が必要なら Worker は対象候補になる。選んだ role の全 request に、MCP を使わない project でも二定義が乗る。入口を常時出す role と、個々の server の `roles`（既定は `["worker"]`）がその role に実行を許すかは別の判断である。
3. **「後から追加」はどこまでか。** 初版は新 server ID の明示採用だけでよいか。既存 server に増えた tool、既存定義の更新、自動追従まで含めると、衝突・失効・進行中 call の扱いが広がる。
4. **誰がいつ接続を開始してよいか。** 推奨どおり server 承認と「この run に追加」を分け、operator の明示操作をターン間で適用してよいか。設定保存・検索・復元だけでは接続を増やさない。
5. **主経路と指標は何か。** サブスク・互換経路をまたぐ途中追加なら案 2、公式 Responses で発見後の直接呼び出しが重要なら 1b、既知 catalog の文脈占有が問題なら 1a を比較する。wire bytes、未キャッシュ入力、初回の有用な call までの時間・成功率のうち、何を優先し、どこまでを許容するか。**主経路が Codex サブスクまたは公式 Responses なら、案 2 の実装判断に先立ち、末尾 `additional_tools` の実 API 確認を行うか。** 実モデル試行の provider・モデル・認証経路・dialect と許容範囲は、計測前に記録する。
6. **B は「新 builtin が見える」で十分か。** 十分なら変更しない。可視 builtin が増えても再起動時の一度の再読込すら許容できない場合は、現行の B では満たせない。末尾追記は純追加についての未確認候補であり、一般の builtin 更新の代替でも、MCP 専用入口の権限を広げる理由でもない。

## 合意済み設計制約

| ID | 範囲 | 制約 | 根拠 | 検証 |
|---|---|---|---|---|
| C1 | 全 provider の通常ターン | 既送の tools 配列、instructions、settings、affinity key、ToolResult を変えない。後追加の定義は会話末尾の新しい項目としてだけ渡す。 | `AGENTS.md`「Cache correctness gate」、§1・§4 | 入力由来 mock と `assert_append_only` |
| C2 | 再起動 | tools-only boundary は build 由来の builtin 差分だけに使う。MCP の再 discovery、権限変更、provider mode 切替を載せない。compaction と model switch を tool 一覧の差し替えに使わない。build 由来でない boundary を新設しない。 | `AGENTS.md`「Cache correctness gate」、§1 | §6「出荷時と B」と負の対照 |
| C3 | B | 現行の復元動作と契約を変えない。 | §3 保留理由 4、案 0 | `startup_recovery`・`planned_exec_cache` の既存テストを維持 |
| C4 | 履歴 | 失効しても過去の検索結果を書き換えず、新しい error ToolResult を足す。eager に戻しての自動 retry はしない。 | `AGENTS.md`「Cache correctness gate」、§4-6 | §6 の取消しシナリオ |
| C5 | native | 未確認の経路に native の field を送らない。モデル名や「互換」だけで有効化しない。提示方式は run に保存し、通常ターンで切り替えない。 | §2・§5 | 該当 wire に native field がない |
| C6 | テスト | 入力由来 mock と独立した wire 検査を併用する。固定の cached-token 数や hash だけで合格にしない。 | `AGENTS.md`「Cache correctness gate」 | `scripts/check-cache-contracts.sh` |
| C7 | 案 2 の入口定義 | 定義は固定とし、server 名や現在の一覧を説明・enum・system prompt に入れない。MCP 専用とし、汎用 dispatcher にしない。`run_js` の allowlist を広げない。 | §4、ADR 0039:94 | 全 request で tools が同一 |
| C8 | 案 2 の呼び出し | 検索は権限を与えない。呼び出しは直接 call と同じ per-call 検査・承認・監査・出力制限を通す。副作用が不明な call は再送しない。 | §4-4・§4-5、`service.rs:630-672`、`registry.rs:262-305` | 取消し・role 除外・定義変更の後、古い `ref` で実行されない |
| C9 | 案 2 の入口可視性 | 可変の project 設定、承認、接続状態、MCP の有無で出し入れしない。 | §4、`AGENTS.md`「Cache correctness gate」、`tools.rs:118-121` | MCP ゼロの project でも対象 role の tools が同一。同 build の再起動は append-only |
| C10 | 案 2 の出荷 | 入口の導入は既存の build 由来 boundary（planned / non-handoff）だけを通る。旧 build の会話へ通常ターンで挿入しない。旧会話だけ boundary を避ける仕組みは範囲外。 | §4、`AGENTS.md`「Cache correctness gate」 | §6「出荷時と B」 |
| C11 | 末尾の `additional_tools` | 対象の認証・モデル・dialect で実 API を確認するまで、adapter と保存形式を変えない。B の代替にしない。Codex Lite の先頭項目の位置・内容・ID を変えない。 | §2・§3 | 該当 wire に末尾項目がない。`codex_responses_lite` の既存テスト |
| C12 | 案 2 の追加記録 | 記録の保存後のターンから公開し、失敗時は半登録しない。復元は接続しない。記録は保存 MCP snapshot と同じ継続経路で渡し、独立した fresh run や子 run に伝播しない。 | §4-1〜§4-3 | §6「A：失効・失敗・継続」 |
| C13 | 進行順 | 2a/2b は、手順 0 で「新しい子への委譲では足りない」と確認し、§7-1・2・5 の回答を得た後に始める。許容範囲は測定前に記録する。 | §5 手順 0、§7 | 記録された測定結果と事前の基準 |
| C14 | 案 0（現行の A） | 追加・承認後の MCP は、その後に始まる run（新しく委譲した子を含む）が自分の role で discovery した分にだけ現れる。既存 run の tool 一覧は増やさない。子の開始で親の wire に生じる変化は末尾追加だけとする。 | §1 の表、`docs/mcp.md:550-555`、`mcp_setup.rs:89-97` | §6「A の現行基準」と既存の `mcp_live_changes_and_new_run_alone_refreshes_tools` |

## 未合意の提案・未解決の質問

- **旧会話だけ出荷時の boundary を避ける仕組み**（§4「入口の可視性と出荷コスト」）。現案の対象外で、別設計が必要。
- **末尾 `additional_tools` の採用**（§3）。対象 API・認証・モデル・dialect で実 API 確認が済むまで保留する。
- **benchmark run での入口の扱い**（§5 2a）。使えない tool を catalog から外す既存挙動と checkpoint/replay への影響を踏まえて、2a 着手時に決める。
- **operator の明示操作でだけ discovery を始めること**（§4「MCP の採用・検索・実行」）。設定保存・検索・復元だけでは接続を開始しない案について、§7-4 の回答待ち。

§7 の 6 問は回答待ちであり、この文書では追加の実装承認を意味しない。
