# PR 1A-i 試験記録：MCP 保留と逐次 batch

**判定：offline ゲート合格。Linux で timeout 時に CLI を強制終了する経路が必要。**
短縮した実 timeout での判定は `question-0a7ae0741af0a402efe0b68dba037849` の回答に従った。
SDK 単体で無期限に保留できたという意味ではない。

## Pin と隔離

- Linux x86_64、Node v24.22.2、`@anthropic-ai/claude-agent-sdk` 0.3.329。
  npm manifest の `claudeCodeVersion` と同梱 Linux x64 実体の `--version` はともに 2.1.329。
- npm tarball の SHA-512 をそれぞれ npm manifest の `dist.integrity` と照合してから展開した。
  - `@anthropic-ai/claude-agent-sdk` 0.3.329: `sha512-aKVIgPBmgNHBoNXUFG5eVJXudDd+amObxT6QH9b6R2yGKf4eisPZ3Ij5RSpkFHDvJvaZy8m1AJeEkbKSusTU/Q==`
  - `@anthropic-ai/claude-agent-sdk-linux-x64` 0.3.329: `sha512-TKHcN+kOwG1Q6meOhKu9ZCJPUsXRL4dgx07R1BPgm0vREPpsSxaET5w7LuCs4pLIQgATJdqj6hjWtejDhVszNA==`
- CLI 実体 SHA-256: `30e2724e2aecb1bf5dc9f3130901afb71c5fa229051c190a6d7ad9aff6378d6d`。
  `sdk.mjs` SHA-256: `faae08e9641391470f66a4ffe2f9e3a9a1516e30d96ecd2c7365f33ecade9933`。
  試験 launcher SHA-256: `968d03107024a0a6130df3c107e162976f788a729072175d99b73ca44dd7c22d`。
- `bwrap` の user/net/PID namespace、空の home/config/work、明示 allowlist 環境。
  毎回 SDK import・CLI 起動前に `lo` のみ UP、IPv4/IPv6 route 各 0、loopback HTTP 成功、
  IPv4/IPv6 直接接続とも `ENETUNREACH` を確認。認証は dummy OAuth のみ。子の upstream は
  `ANTHROPIC_BASE_URL` の loopback HTTP mock。実認証・実サービス・official TLS 分岐は試験しない。
- CLI init と最初の Messages 本文の両方で `mcp__evorch__hold` のみを観測。
  runner に実 executor はなく、結果は合成文字列。各 Messages の到着を本文読取りより先に数え、
  initial request の catalog/schema/model に基づく SSE と、ID・内容を独立に検査する continuation を返す。

## 1. Timeout

SDK 型宣言 `sdk.d.ts:655–696, 4903–4909` の公開設定 `createSdkMcpServer({ timeout: ms })`。
`sdk.mjs` の `sdkMcpServerConfigs` (offset 1382476) が CLI 初期化へ渡す。
CLI 実体の埋め込み JS の下記位置（すべて 0 始まりのバイト offset）で確認した。

| Offset | 根拠 |
| --- | --- |
| 361503013 | `var Im=1e8`：既定 **100,000,000 ms = 27時間46分40秒** |
| 361510385 | `ui(e)`：サーバー `timeout`（1,000 ms 以上）→ `MCP_TOOL_TIMEOUT` → `Im` の優先順。1,000〜2,147,483,647 ms へ clamp（上限定数は 309105001 付近）。 |
| 361510627 | SDK 型は通常の MCP idle watchdog 対象外。別の host 設定が与えられれば SDK 専用 idle watchdog もあり得る。この試験では与えていない。 |
| 361665608 | `Nn` で `ui` の実効値を `setTimeout` に渡す。期限で `MCP tool timeout` のエラーを作る。 |

公開オプションを 1,500 / 2,500 ms に設定し、CLI の実 timeout を跨いだ。防御なしでは自動 continuation
が起きる。合格する構成は次節の強制終了付き。設定なしの試行では 60,004 ms 保留し、期限イベント・
後続推論とも 0。既定値そのものを実時間で跨いだ試験ではない。

## 2. Continuation 防止

時刻は最初の MCP callback から `performance.now()` で計測。すべて MCP 応答は保留したまま。

| 試行 | 設定 ms | 計測区間 ms | timeout hook ms | 後続 Messages | MCP callback / 再発行 |
| --- | ---: | ---: | ---: | ---: | ---: |
| timeout 陽性対照 | 1,500 | 3,506 | 1,511 | 1（1,519 ms） | 1 / 0 |
| timeout 陽性対照 | 2,500 | 4,502 | 2,506 | 1（2,517 ms） | 1 / 0 |
| `abortController.abort()` | 2,500 | 4,506 | 2,503 | **1**（2,513 ms） | 1 / 0 |
| 未応答 hook で CLI `SIGKILL` | 2,500 | 4,504 | 2,510 | **0** | 1 / 0 |
| 同、hook を 1,000 ms 未応答で維持 | 1,500 | 4,002 | 1,563 | **0** | 1 / 0 |

陽性対照では同じ ID の `is_error: true` が次の推論に送られた。SDK abort は stdin EOF を先に送り、
シグナルには約 2 秒の猶予がある（`sdk.d.ts:2646–2656`、`sdk.mjs` の offset 1336721 と 1350050 付近）。
この方法では hook で検出できても次の送信を止められない。

CLI は `PostToolUseFailure` の制御応答を待つ（`sdk.d.ts:2852–2864`、CLI offset 348250758 の
`await this.sendRequest({subtype:"hook_callback", …})`）。未解放 call の timeout を同 hook で ID 照合し、
応答や EOF を送る前に公開 `spawnClaudeCodeProcess` で保持した CLI 子に `SIGKILL` を送った。
2試行とも子のシグナル終了と SDK stream 終了を確認。1 秒保留する対照でも kill 直前の後続要求は 0。
実 tool 実行なし、MCP 応答返却 0、MCP 再発行 0。製品の checkpoint や復元を試したわけではない。

## 3. 逐次 batch と ID

`CLAUDE_CODE_MAX_TOOL_USE_CONCURRENCY=1` で逐次経路を強制した（CLI offset 328306292, 351255563）。
同名・同引数 `{}` の `toolu_gate_z` と `toolu_gate_a` を 1 つの SSE assistant message で返した。

| 経過 ms | イベント |
| ---: | --- |
| 390 | 最初の MCP callback のみ到達済み。assistant の確定 block を message ID で集約し、`message_stop` で 2 件を含む `Completed(ToolUse)` 相当を 1 回通知。 |
| 896 | 500 ms の保留後、後続推論 0・callback 1・結果返却 0 を検査。host 結果を **a → z** の逆順に格納して、継続を許可。 |
| 896 以降 | **z を返した後に** a の MCP callback。`extra._meta["claudecode/toolUseId"]` で確定 call の ID・名前・引数を照合し各結果を一度だけ返却。 |
| 929 | 後続 Messages 1 件に z → a の `tool_result` が正しい ID・内容と結び付いたことを mock で検査し、SDK 正常終了結果を観測。 |

`claudecode/toolUseId` の CLI 付与箇所は offset 361609262。配列の位置、MCP JSON-RPC ID、
名前と引数の一致だけでは対応付けない。最初の実験では CLI が後方の text result に独自 reminder と
改行を足していたため、wire oracle は区別可能な reminder を別扱いし、合成結果本体は完全一致を検査した。
これはキャッシュ契約や製品の画像・artifact の試験ではない。

## 再現

固定 tarball を検証し、試験専用ディレクトリの `pkgs/sdk` と `pkgs/native` に展開する。
SDK の同梱 `sdk.mjs` と CLI 実体を直接使い、`npm install` や `npx` は不要。
Nix store 上の Node、iproute2 `ip`、glibc loader を絶対パスで指定する。

```sh
sh sidecars/claude-agent-sdk/offline-gate.sh "$TMPDIR/mcp-hold-gate/pkgs" \
    "$node" "$ip" "$loader" hard-kill 2500 4500
```

引数末尾は `observe 1500 3500`、`observe 2500 4500`、`guard 2500 4500`（既知の失敗を再現し exit 1）、
`hard-kill 1500 4000 1000`、`batch`、`default` に置換可能。

## 1A-ii/iii への引継ぎ

- 製品 bridge は evorch の server に **100,000,000 ms を明示**するのを推奨（既定と同値で ambient
  env に左右されない）。無期限ではないので値に依存せず、未承認の timeout/error で fail closed。
  `PostToolUseFailure` が応答待ちの間に管理下の子を強制終了できることを製品境界で再検証する。
  通常の `abort()`、pipe EOF、あるいは合成結果を観測してからの事後停止を代用しない。
- 待機/確定位は host に残し、SDK echo や未完了 session の transcript を意図や再実行の根拠にしない。
  この試験は 1A-ii の process guard・spawn ledger や 1B の永続化・復元を代替しない。
  同名・同引数も ID で照合し、欠落・不一致時は順番による fallback をしない。
- ピン更新で、hook のブロッキング、強制終了前の送信ゼロ、batch 境界と ID metadata を再検査する。
  Linux 以外、実サービス由来の設定、hook ACK が欠けた状態で host 自体が長時間停止する場合は未検証。
  テストにない設定・OS で強制停止が保証できなければ SDK backend を立ち上げない。

---

# PR 1A-ii / 1A-iii 製品構成での再検証（offline、dummy 認証、上流は loopback TLS mock）

1A-i の試験コード（`offline-gate.*`）は上の証跡として残す。以下は製品の bridge（`bridge.mjs`）・bwrap 境界（`crates/sandbox/src/inference.rs`）・制限付き中継（`crates/sandbox/src/egress.rs`）・Rust launcher（`crates/providers/src/provider/claude_agent_sdk/`）を使った再検証で、試験は `crates/providers/tests/claude_agent_sdk_bridge.rs`（`#[ignore]`、`EVORCH_CLAUDE_AGENT_SDK_BUNDLE` が必要）。実アカウントへの通信はない。

## 再現

process guard の helper bundle（`EVORCH_PROCESS_GUARD_BUNDLE`）が必要で、無いと launcher は起動を拒否する。`.agents/skills/sandbox-build/scripts/with-dev-env.sh` 経由で cargo を実行すると自動で用意される。

```sh
nix build .#claude-agent-sdk-bridge --out-link $TMPDIR/bridge
EVORCH_CLAUDE_AGENT_SDK_BUNDLE=$(readlink -f $TMPDIR/bridge) \
  .agents/skills/sandbox-build/scripts/with-dev-env.sh \
  cargo nextest run -p providers --test claude_agent_sdk_bridge --run-ignored only --no-capture
```

## 引継ぎ事項の再検証

| 1A-i の前提 | 製品 bridge での結果（試験名） |
|---|---|
| MCP timeout は既定と同じ 100,000,000 ms を明示 | `start` frame で明示し、`ready.mcp_timeout_ms` に採用値を返す。既定値の一致を確認（`the_effective_catalog_is_one_evorch_server_with_no_builtin_tool`、`the_mcp_timeout_default_is_the_clis_own_value_written_out`） |
| timeout 時は `abort()` でなく、`PostToolUseFailure` に応答する前に CLI 子を SIGKILL | 1,500 ms に設定して発火させ、`fatal(mcp_tool_timeout)` を受信、bridge 終了、プロセス木消滅、mock への推論は 1 件のまま、ledger に未回収なし（`an_mcp_timeout_kills_the_cli_before_any_followup_inference`） |
| 逐次 batch は host に 1 回の `Completed(tool_use)` | 同名・同引数 2 呼出しが 1 つの `completed` に入り、`tool_call` frame より前に届く。CLI は 2 件目を 1 件目の応答後に発行する。拒否（is_error）と承認が各 ID に正しく対応し、host が全て応答するまで継続推論 0（`a_held_batch_waits_for_the_host_and_a_denial_reaches_the_model_as_an_error`） |
| 保証できない環境では起動しない | bwrap 欠落・catalog 不正（重複名・非 object schema）・名前空間に `lo` 以外が存在・直接接続が `ENETUNREACH` でない、のいずれでも起動失敗。bwrap 欠落時は子 0 件（`a_missing_bubblewrap_refuses_to_start_and_spawns_nothing`、`an_unrepresentable_catalog_is_refused_at_start`） |

## 1A-ii

`the_child_reaches_only_the_allowed_destination_and_sees_no_host_state`: bwrap 内で `ENETUNREACH`（v4 文書用・v4 公開・v6）、中継は許可宛先 `api.anthropic.com:443` のみ 200 でトンネル、`example.com:443` は 403、`/` は `dev home lib64 nix proc run session tmp work` のみ、PID 2、host の workspace・HOME・runtime dir・fake core socket・fake keyring・`/etc/passwd` は全て不可視。`the_effective_catalog_...`: SDK 実効 tools は `mcp__evorch__*` のみ（組み込み 0）、mcp_servers は `evorch` 1 個（外部 0）、mock が受けた `tools` も同一。

## 1A-iii 資源（Node 24.19.0、SDK 0.3.329、Claude Code 2.1.329、linux 7.3.6-cachyos x86_64、bwrap、mock 応答 404 for `/api/claude_code/*`）

`session_cost_is_measured` の出力（`MEASURE` 行）。1 session のプロセスは bwrap 2（launcher と PID namespace init）・node 1（comm は `MainThread`）・claude 1 の計 4。入力待ち（ready 後・1 turn 後）のプロセス木 RSS は約 266–283 MiB / 約 287–298 MiB、PSS は約 254–274 MiB / 約 275–289 MiB。起動（bwrap 起動から ready）は約 0.33–0.42 s（Claude Code 実体の SHA-256 検証 約 0.18 s は別）で、環境により `start→ready` が 2.5 s 程度まで揺れた回がある。`/api/claude_code/settings` と `policy_limits` に mock が `{}` を 200 で返すと CLI の再試行で約 5.2 s かかる。CLI は `NONESSENTIAL_TRAFFIC` 無効化後も `api.anthropic.com:443` へ `POST /v1/messages`・`GET /api/claude_code/settings`・`GET /api/claude_code/policy_limits` を送るので、中継の許可宛先は当面この 1 件のホストで足りる。

## 残存子 0

終了（`shutdown`）、ホスト取消（process group kill）、MCP timeout のいずれの後も、試験開始時に採取した全 PID が消え、`SpawnLedger` の `registered == reaped`、未確認 0（`two_turns_...`、`cancelling_from_the_host_leaves_no_descendant`、`an_mcp_timeout_...`）。

## 未検証（1B 以降）

実認証面（K9）、transcript 副本の回収時点（run 終端・thread 削除）、runtime/routing 側の拒否・取消・承認待ちとの接続、Linux 以外（`flake.nix` の package は `x86_64-linux` のみ）、CI での bundle の nix build と `--ignored` 試験の実行。

## レビュー指摘（ラウンド 1）後の launcher の制約

- **上流は明示した loopback mock のみ。** `BridgeConfig::offline` は `LoopbackUpstream`（loopback アドレスと mock の CA ファイルが必須）と core 所有の `SpawnLedger` を必須引数に取る。公式宛先・実ネットワーク connector を選ぶ経路は launcher にない（中継の `global_only_connector` は `crates/sandbox` に残るが launcher からは使われない）。loopback 以外のアドレスは `LoopbackUpstream::new` が拒否する（`only_a_loopback_upstream_is_accepted`）。
- **ledger 必須。** bwrap の probe と bridge の両方が同じ ledger に登録される。
- **Ready 受理前の実効 catalog 照合。** 接続済みの `evorch` がちょうど 1 個で、その tools が host の catalog と一致しなければ `CatalogMismatch` で起動失敗（空・未接続・名前違い・不足・過剰・重複・外部 server・host catalog 空を `an_empty_unconnected_or_unexpected_effective_catalog_is_refused` で検査、正常系は E2E の全試験）。
- **中継を作れないときの起動失敗。** `an_unavailable_relay_refuses_to_start_and_nothing_reaches_the_upstream`: 中継 socket のパスが `sun_path` を超える work_dir で起動すると `Spawn` エラー、ledger の登録 0、mock への到達 0、socket は残らない。
- 再測定（同 head の別実行）では入力待ちの RSS が ready 後 約 317 MiB、1 ターン後 約 330 MiB で、上の測定（約 266–298 MiB）より大きい。ホスト負荷・実行順で揺れるため、範囲として約 266–331 MiB と読む。

## 1B-a（routing・runtime 接続）

- 設定は `[providers.X] backend = { type = "agent-sdk", offline_mock = { bundle, address, ca_file } }` のみ。`anthropic-subscription` 以外、loopback 以外の `address`、`/nix/store` 外の `bundle` は読み込み時の設定エラー。`offline_mock` は必須で、実サービスへ向ける表現は存在しない。`bundle` は実行時にも `BridgeBundle::open_trusted`（bundle と manifest の全パスが `/nix/store` 配下）で再検証する。
- tool は SDK 内で実行しない。SDK の確定 batch を 1 回の `Completed(ToolUse)` として agent loop に渡し、host が許可した後に各 ToolResult を対応する MCP 呼出しへ 1 回だけ返す。
- run の終端（`publish_terminal_relay`）で session の process group を kill し、その後に transcript 副本を削除する。core 起動時は、死んだ pid の副本ディレクトリだけを掃除する（生きている別 core の副本は残す）。
- 計数：このリポジトリには Claude の offline tokenizer がない。`claude_agent_sdk_input_size` は cache 対象の入力のバイト数（billing header と `cache_control` を除く system + tools + messages）と、製品の estimator と同じ 1 token = 4 byte の推定値を出す。これは token の実測値ではなく、段階 2 の前に検証済みの計数方法が必要。
- 1B-b へ：binding の保存・復元、明示 compaction、model switch、両 restart と境界ごとの cache 確認、bridge の resume/seed frame、ユーザー添付画像（現状は明示エラー）。
- CI：runtime group で `nix build .#claude-agent-sdk-bridge` を行い `EVORCH_CLAUDE_AGENT_SDK_BUNDLE` を設定する。bundle がなければ試験は失敗する（skip しない）。

## 1B-a レビュー指摘（ラウンド 1）後

- **quota / OAuth refresh（must 1）。** `agent-sdk` profile は `ProviderProfileConfig::quota_supported()` が false になり、native の quota 取得・OAuth refresh の対象から外れる（保存済み login があっても、設定の再読込で native から切り替えても 0 リクエスト。`workbench-host` の `agent_sdk_profiles` 3 試験）。利用率の観測は SDK 側の rate-limit 通知に限り、手動 refresh は提供しない（機能差）。
- **ToolResult の転送（must 3）。** host の ToolResult は 1 frame（4 MiB）に収まらないことがあるため、`tool_result_begin`（block の種類・MIME・長さ）→ `tool_result_chunk`（1 MiB 以下、text は文字境界）→ `tool_result_end` の bounded stream にした。上限は 64 block・32 MiB で、超過は短縮せずエラー。bridge は長さの一致と完了を検証してから MCP 応答を 1 回だけ返す。試験：Rust `a_result_above_one_frame_...`（5,242,880 byte の base64 画像と非 ASCII の text が内容・MIME・順序を保つ）、Node `result-stream.test.mjs`（3,932,160 byte の画像）、E2E `an_image_near_the_host_limit_is_delivered_and_a_small_one_arrives_unchanged`（約 3.9 MB の実 PNG が frame を超えても run が終了し、小画像は mock が受けた wire で MIME・バイトとも不変）。**限界：** Claude Code 自身が大きな画像を再エンコードして（image/jpeg）モデルへ送るため、大画像の「モデルへの wire 上のバイト一致」は SDK 所有部分であり保証しない。host→bridge の転送が無欠であることは単体試験で示す。
- **ToolResult と同時に届く追加入力（must 2）。** 方式 B を採用した。agent loop が host の順序で「tool result と、同じ turn に溜まった user 入力」を渡すと、bridge は入力を SDK の入力ストリームへ `priority: "next"`・固有 uuid 付きで先に積み、SDK が読み取った後で MCP 結果を返す。Claude Code は `--replay-user-messages` でその uuid を echo するので、これを「SDK が実際に受け取った」証拠（`input_consumed`）とし、これが来ないまま推論または turn が終わったらエラーにする（入力を黙って落とさない）。CLI は入力を、その結果と同じ推論の tool_result の system-reminder として畳み込む（`<system-reminder>The user sent a new message while you were working: ...`）。結果は 1 回だけ返り、実行は増えない。試験：E2E `follow_ups_that_come_with_a_tool_result_reach_the_same_inference_in_order`（3/3 回成功、request は 2 件のまま、先頭の入力が後の入力より前）、convert の単体試験（順序、結果より前の入力、画像）。**限界：** 入力は独立した user message ではなく結果の reminder として届く（SDK 所有の表現）。ユーザー添付画像は引き続き明示エラー。
- **生成設定（must 4）。** SDK は設定を黙って無視するので、扱えるものだけを渡し、扱えないものは送信前にエラーにする。`max_tokens` は環境変数 `CLAUDE_CODE_MAX_OUTPUT_TOKENS`、`reasoning_effort` は SDK の `effort` option（`low|medium|high|xhigh|max`）で渡し、Claude Code が実際に送る request の `max_tokens` と `output_config.effort` で確認する（`the_output_limit_and_the_reasoning_effort_reach_the_request`）。拒否：`temperature`（SDK に option がない）、`max_tokens: 0`、そのモデルが対応しない effort と `none`（thinking を切る option がない）（`settings_the_sdk_cannot_honour_are_refused_before_anything_is_sent`、`generation_settings_are_passed_on_or_refused_never_ignored`）。**制約：** effort と上限は session 開始時に固定され、run の途中で変わると「session を再構成できない」明示エラーになる（再 seed はしない）。native との機能差であり、1B-b の model switch で扱う。 **Superseded for the effort part (runtime discovery, see "Reasoning effort reported by the launched session" below):** which efforts a model takes is no longer a host table; the host refuses `none`, unknown levels, `temperature` and over-limit values synchronously, and judges the level against what the launched session reports.
- **SDK cache E2E の独立 assertion（must 5）。** `the_host_owned_input_survives_a_tool_result_and_the_normal_turn_after_it`：tool 呼出し → tool result 後の step → 通常の follow-up の 3 request について、SDK の wire 表現と独立に、host の instructions がちょうど 1 回・不変、catalog が host の tool のみ・同順・host の schema と description、role・text・call と結果の ID・`is_error`・内容が host の記録どおり、各 request が前の request の host 所有部分（過去の結果を含む）を不変の prefix として保つ、を検査する。同じ実 request を過去結果の書換・catalog の並べ替え・schema 変更・instructions 変更・過去の role/ID 変更・履歴の flatten に変異させ、いずれも検出されることを負例として確認する。SDK 所有の reminder と `cache_control` の位置は比較から除く。
- **入力量の表（再計測）。** 上限 64,000 と同じ設定の native 側も含め、`max_tokens` が実 request に反映されていることを表の前提として検査した。値は前回と同じ（SDK 最大 72,004 byte ≒ 18,001 token 相当、native 70,212 byte ≒ 17,553。いずれも byte 数と 1 token=4 byte の推定で、token の実測ではない）。
- **thread 削除の実経路（任意）。** `stop_retention_idle` は workbench host の永続化 bridge の flush を待つ gate（pending 書込みを数える）を通るため、runtime のみの rig では通せない。host 側の retention 試験が実経路を、ここでは同じ stop 後の回収を検査する。

## 1B-a レビュー指摘（ラウンド 2）後

- **protocol version（must 2）。** frame の集合が変わった（分割 tool 結果、`queue_input`、`input_consumed`、`start` の生成設定）ので、両側の `PROTOCOL_VERSION` を 2 にした（Rust `protocol.rs`、Node `frames.mjs`。同値であることは `both_ends_of_the_pipe_speak_the_same_protocol_version` で照合）。旧 bundle（protocol 1）は handshake で `start` を送る前に拒否され、エラーに期待する版・実際の版・再ビルド手順（`nix build .#claude-agent-sdk-bridge` と `backend.offline_mock.bundle` の更新）を示す。互換層はない。試験：`a_bundle_of_another_protocol_is_refused_with_how_to_rebuild_it`（単体）、`a_bundle_of_the_previous_protocol_is_refused_before_anything_is_sent`（protocol 1 を名乗る bundle で起動し、`Startup` エラー・mock への到達 0・ledger の残存 0。bridge test、`--run-ignored`）。
- **出力上限（must 1）。** Claude Code 2.1.329 は `CLAUDE_CODE_MAX_OUTPUT_TOKENS` をモデル別の upper limit まで黙って下げる（例：Haiku 4.5 は 64,000）。`limits.rs` の表（行にないモデルは CLI が仮定する 128,000）を超える `max_tokens` は、理由付き（値・上限・Claude Code の版）で送信前に拒否する。表は `PINNED_CLAUDE_CODE` に結び付き、`pin.json` の版と違えば `the_tables_are_tied_to_the_pinned_claude_code` が落ちて再確認を促す。再確認の手順：ignored の bridge test `the_pinned_cli_lowers_a_larger_limit_to_the_upper_limit_the_host_assumes`（host の検査を通さず上限の 1,000,000 を bridge に直接渡し、実 CLI の request の `max_tokens` を行ごとに照合）と、runtime E2E を再実行して `limits.rs` を更新する。host の既定上限（`anthropic_output_limits.rs` の各モデル）がすべて CLI の上限以下であることは `the_hosts_default_limits_are_within_what_the_cli_sends` が照合する（unlisted の 4,096 を含む 22 モデルが拒否されず、request に既定値が載る）。runtime E2E `an_output_limit_is_carried_to_the_models_upper_limit_and_refused_above_it`：上限の異なる 2 モデル（Sonnet 4.6 = 128,000、Haiku 4.5 = 64,000）で、上限ちょうどは同じ値が request に載り、上限 + 1 は拒否で `/v1/messages` 0 件・子プロセス 0 件。
- **effort（先回りの 1 件）。** CLI は effort をすべてのモデルで request に載せるわけではない。budgeted thinking のモデル（Haiku 4.5、Sonnet 4/4.5、Opus 4、Sonnet 3.7）は option を無視し、`claude-opus-4-0`/`claude-opus-4-1` は CLI が認識せず頼んでいない adaptive な effort を載せる。許可は `limits.rs` の `EFFORT_MODELS`（17 モデルの正確な ID）と、native が対応する水準 ∩ SDK の option（`low|medium|high|xhigh|max`。`none` は option がない）の組だけ。E2E `an_effort_is_allowed_exactly_where_the_cli_carries_it` は許可した全モデル・全水準の組（50 超）で request の `output_config.effort` が頼んだ値になることを確かめ、許可しない組（Haiku 4.5・Sonnet 4/4.5・Opus 4/4.1・Sonnet 3.7 の effort、`xhigh` を持たないモデルの `xhigh`、`none`、未知の水準）は送信前に拒否され mock に到達しないことを確かめる。**機能差：** native が対応する effort のうち、上の組以外（budgeted thinking のモデルなど）は SDK backend では使えない。 **Superseded (runtime discovery):** `EFFORT_MODELS` and the shared model table were removed. The basis of the judgment is the `ModelInfo` list of the launched session (`supportsEffort`, `supportedEffortLevels`, `resolvedModel`), matched as described below; the budgeted-thinking models still take no effort because their rows carry none.
- **追加入力の次ターンまでの照合（must 3）。** `input_that_rides_a_tool_result_stays_in_the_prefix_of_the_next_normal_turn`（`claude_agent_sdk_cache`）：承認待ちの tool 呼び出しに 2 件の追加入力（改行・非 ASCII・`<` を含む）を溜めて「次のターンに届ける」→承認→通常入力、の 3 request を実 SDK で通す。確認する 4 点を別々に照合する：（1）追加入力は SDK の user-input の外枠（reminder の `The user sent a new message while you were working:` から `Address the message above ...` まで）の中に host の文字列のまま（2 件は `\n\n` で連結）ちょうど 1 回あり、tool 結果の本文（`contents of a.txt`）・call ID（`toolu_mock1a`）とは別の part で、独立した user message ではない；（2）結果の本文と ID は外枠と別に取り出せる；（3）次の通常ターンの request でも、同じ位置に同じバイト列で残る（prefix 一致、追加入力を含めて）；（4）入力由来 mock の cache 判定が 2→3 件目でも許容差内。正規化は外枠だけを外して中身を host の入力として残し、落とした reminder に host の文字列が含まれていれば失敗にする。負例：書換・削除・重複・位置移動と、落とされる reminder への host 文字列の混入、の 5 種を検出する。
- **thread 削除（任意）。** 引き続き対応しない（上記のとおり retention の実経路は workbench host の永続化 bridge を要する）。

---

# PR 1B-b1：binding の永続化・resume・回収（offline、dummy 認証）

- **protocol 3。** `start` に `session_id`（host が決める UUID）と `resume` を足した。新規は `sessionId`、復元は SDK の `resume` に渡す。`session_init` の ID が host の記録と違えば step を失敗にする。旧 bundle は handshake で `start` の前に拒否される（互換層なし）。
- **配置。** 副本（SDK transcript）は `<base>/runs/<digest>/config/`、binding は同じ directory の `binding.json`。relay socket だけは従来どおり core の pid 配下（`<base>/<pid>/`）に置く。起動時の掃除は pid 名の directory だけを対象にし、`runs/` は触らない。
- **binding の中身。** run・profile・非秘密の account 識別子（offline は `offline-dummy`）・SDK session ID・版（protocol／SDK／Claude Code／Node）・model／instructions／catalog の digest・生成設定・host の確定位置（message 数＋ shape の fingerprint）・SDK の確定位置（assistant message の数と最後の ID）・未回答 call・所有 core の pid。各 step の確定後に atomic に書き換える。
- **resume の条件。** 所有 core・profile・account・版・設定・未回答 call なし・host 履歴との一致・transcript との一致のすべてが成立したときだけ resume する。どれかが外れた run は理由と回復手段つきのエラーで終わり、他の run には影響しない。この PR では seed しない（副本の欠落・版差・未回答 call は明示エラー。構造化 seed は 1B-b2）。
- **回収。** 再開予定の停止（`suspend_all`、core の停止）は副本を残す。run の終端と thread の削除（`release_run`）は子孫と副本を 0 にする。
- **起動時の版照合。** core は bundle を開くとき、その Claude Code が生成設定表（`limits.rs`）の対象版であることを確かめる。handshake でも bridge が報告した版を同じ表の版と照合する。

## 1B-b2 PR 1a（block 転送）

- **user 入力も ToolResult と同じ bounded block stream にした。** `turn`／`queue_input` の text 1 frame をやめ、`input_begin { input: "turn"|"queue", id, blocks }` → `input_chunk { id, block, offset, data }` → `input_end { id }` で、text と image の block を宣言順・上限付き（64 block・32 MiB・1 chunk 1 MiB、frame 4 MiB は不変）で運ぶ。`tool_result_chunk` にも同じ `offset`（その block の先頭から何 byte 目か）を足し、chunk の欠落・重複・順序違いを block 内でも検出する。
- **送信前に失敗する。** Rust は stream 全体を `validate_stream` で検査し（begin が先頭、各 block の chunk が `offset` 順で宣言長に一致、end が 1 回で最後、他 stream の frame なし、EOF＝end 欠落なし）、全 frame を encode してから 1 回で書く。壊れた stream は 1 byte も書かれない。上限超過・空・MIME または data のない image・id 空も送信前にエラー。chunk は JSON エスケープ後も frame に収まるよう、data 1 MiB とエスケープ後 3 MiB の早い方で、文字境界で切る（制御文字は 6 byte に広がる）。
- **bridge。** begin から end までを `InputAssembler` が組み、全 block が宣言どおりそろってから初めて SDK に渡す。欠落・重複・順序違い・長さ違反・stream の割り込み・別 stream の混在は `ProtocolError`（bridge は CLI を kill して終了）、end 前の EOF は `host closed mid-stream`。text 1 block のときは従来どおり content を文字列で渡し（wire 不変）、それ以外は text/image の順序付き配列にする。`turn_in_progress`／`no_turn_in_progress` の拒否は stream を最後まで受けてから返す。
- **protocol version 3 → 4。** Rust `protocol.rs` と Node `frames.mjs` を対で更新（同値は `both_ends_of_the_pipe_speak_the_same_protocol_version` で照合）。protocol 3 の bundle は handshake で `start` を送る前に拒否される（`a_bundle_of_the_previous_protocol_is_refused_before_anything_is_sent` は直前の版を名乗る stub で検査）。互換層はない。
- **試験。** Rust 単体：5,242,880 byte の base64 画像と 5 MB 超の UTF-8 text（4 byte 文字・日本語を含む）が frame をまたいで内容・順序・MIME を保つ、境界に掛かる文字を割らない、制御文字で膨らむ text も各 frame が 4 MiB 以内、欠落／重複／順序違い／block 内の入れ替わり／end 欠落／途中 EOF／end 後の frame／別 stream／上限超過が送信前に失敗。Node：同じ入力の再構成と、欠落・重複・順序違い・長さ違反・早い end・別 id・上限が `ProtocolError`。bridge 試験（`--run-ignored`）：text／小 PNG／text が順序どおり・byte 一致で upstream に届く、フレームをまたぐ約 5.2 MB の PNG が CLI に復号できる形で届く（CLI が JPEG に再符号化するため wire 上の byte 一致は主張しない）、拒否された入力は何も送らず session が続く。**限界：** 4 MiB を超える text は CLI が "Prompt is too long" で拒否するためモデルには届かない。frame をまたぐ text の完全性は単体試験で示す。
- **範囲外。** 画像を製品の入力（`convert.rs`／`client.rs`）に接続すること（1b-N／1b-Q）は含まない。`send_turn`／`queue_input` は text 1 block の薄い wrapper のままで、`client.rs` は変更していない。
- **R1 指摘への対応。** 保存 binding の `versions.protocol` は副本の適合性に使わない（`store.rs` の `same_transcript_writer` は SDK・Claude Code・Node の版だけを比べる）。protocol 3 で保存した正常な run は同じ SDK session ID で再開し、次の保存で protocol 4 に更新される。起動した peer の protocol は従来どおり handshake が `start` の前に拒否する（`a_record_of_an_earlier_frame_protocol_still_resumes`、`a_binding_of_the_previous_frame_protocol_resumes_the_same_session`）。bridge 試験は、混在 block の次の通常 turn で、先頭の入力が cache marker を除いて同一のまま prefix に残ること、入力由来 mock の cache が最初の入力全体を再利用することを検査する。あわせて JS 側に chunk・frame の上限ちょうど／+1、不対サロゲートの拒否、chunk ごとに異なる画像データの試験を足した。

## 1B-b2 PR 1b-N（通常の user 画像）

- **新規・常駐の turn に同じ変換を使う。** `convert::plan` が新しい user message の text と画像を宣言順の ToolContent にする（隣り合う text は従来どおり空行で結合し、画像で区切る。空白だけの text は block にしない）。送る前に `check_content`（block 数・総量・MIME・データの有無）と base64 の検査をして、運べない入力は session を起動する前に拒否する。tool 結果に同伴する queue の画像は 1b-Q までは従来どおり拒否し、結果も解放しない。
- **変換を観測する。** bridge は turn の user message に UUID を付け、画像を含む入力だけ、CLI の replay（`replay-user-messages`）を受けた時点で `input_observed { input_id, uuid, sent, replayed }` を返す。各 block は MIME・decoded bytes・画像の SHA-256 で要約する。host は自分の送信内容の要約と `sent` を照合し、`replayed` との差を 1 行にして diagnostic（`ProviderUserImageDelivery`）に出す。変更・不一致・組にできない replay は Warning、そのままなら Info。Info の意味は変えず、この記録だけは既定の `warnings` でも保存する（`DiagnosticEvent::is_user_image_delivery`、`recorder` の保存方針）。明示的な `off` では保存しない。replay が来ない場合は「観測できなかった」と書き、サイズからの推測はしない。診断は位置・MIME・bytes・SHA-256 の先頭 12 桁だけで、画像本体とパスは含まない。
- **protocol version 4 → 5。** `input_observed` を足したので Rust `protocol.rs` と Node `frames.mjs` を対で更新した。互換層はない。
- **試験。** 単体：`convert`（画像単独・text/image/text・結合と分割・空白・運べない画像）、`protocol`（要約・`check_content`・frame の decode）、`input_report`、JS `summarizeBlocks`／`summarizeReplay`。E2E（`claude_agent_sdk_boundary`）：`host_ingress_delivers_small_user_images_in_order_beside_a_tool_image`（新規の画像単独、常駐の text/image/text、同一会話の tool 画像は元 ID の result 内だけ）、`host_ingress_large_user_png_reaches_the_bridge_unchanged_and_the_replay_matches_the_wire`（bridge が受けた bytes は元と同一、replay と wire の JPEG が同一）、`host_provider_refuses_a_queued_user_image_before_releasing_the_result`（1b-Q まで残す負例）。raw SDK の対照試験 3 件は残す。

## 1B-b2 PR 4a（planned handoff の catalog 変更を同 ID の resume で運ぶ）

- **protocol version 5 → 6。** `start` に必須の `system_snapshot` を足した（Rust `protocol.rs`・`session.rs`、Node `frames.mjs`・`bridge.mjs` を対で更新）。`true` は SDK の既定（副本に保存された system prompt と catalog を使う）。`false` は resume のときだけ許され、bridge は `systemPrompt: {type:"custom", prompt, snapshot:false}` を SDK に渡して、CLI に今回の prompt と MCP catalog を使わせる。新規 session で `false` を名乗る `start` は bridge が CLI の起動前に `protocol` で拒否する（`a_new_session_cannot_opt_out_of_a_saved_snapshot`）。旧版の bundle は handshake で拒否され、互換層はない。
- **適用範囲。** `system_snapshot:false` を使うのは、restart の消費済み証拠（planned handoff の証拠、または 4b 以降は cold の seal・boot 証明に対して消費した証拠。新旧 build が異なり新旧 catalog fingerprint が揃った消費済み証拠）が catalog 差を説明し、binding との差が catalog だけのときに限る（`store.rs` の `Evidence::catalog_change`）。証拠は消費時に runtime が実際の旧／新 request の tools から求めた **SDK 有効 catalog の digest**（`effective_catalog_digest`）を持ち、binding の `catalog_digest`（旧）と今回の request の catalog digest（新）の**両方に一致**したときだけ差を説明する。空の build・fingerprint・digest、別の catalog 組を指す正しい形の証拠、新旧の入れ替えは拒否（`a_proven_catalog_change_alone_is_carried_by_the_resume`、`only_a_restart_fact_of_another_build_proves_a_tool_change`）。証拠を消費していない restart（cold の既定の事実を含む）の差、他の差を伴う catalog 差は従来どおり送信前に拒否する。`Launch::Fresh` の既定は変えない。
- **記録。** 運んだ遷移は binding の任意項目 `transition`（方式 `resume_current_catalog`、理由、新旧 build、新旧 catalog fingerprint と digest、session ID、host 位置）に残り、以後の保存でも消えない。以後の resume は catalog が同じでも `system_snapshot:false` を使い続ける（副本が旧 catalog を保持している可能性があるため）。成功は `ProviderSessionBoundary`（Info）の diagnostic で示し、モデル入力には入れない。
- **MCP の実 `tools/list` の観測（R1 指摘 2）。** 製品 bridge と protocol は変えず、試験専用の store bundle `.#claude-agent-sdk-bridge-mcp-observed`（`test/mcp-observed-bundle.nix`、`test/mcp-observer-hooks.mjs`）が、同じ bridge を module loader hook 越しに起動し、MCP server が CLI に返した `tools/list` をそのまま run の config 直下 `evorch-observer/tools-list.jsonl` に追記する（返す内容は不変）。試験は `ToolSpec`（旧・新）から作った期待値と、wire の catalog と**別に**、その順序・description・schema を照合する。hook は 1b-Q で、MCP server が受信した `tools/call`（`mcp-calls.jsonl`）と送った応答（result も JSON-RPC error も、`mcp-responses.jsonl`）も同じ場所に追記するようにした（`tools-list.jsonl` の形は不変）。run の副本は `release_run` で消えるので、試験は session の回収（`wait_retired`）の後、release の前に読む。この bundle は `EVORCH_CLAUDE_AGENT_SDK_MCP_OBSERVED_BUNDLE` で渡し、CI の runtime shard が build して設定する。B／N が加えた host 入力も host の `Message` 期待値と wire で別に照合する。

## 1B-b2 PR 1b-Q（tool 結果に同伴する user 画像）

- **同じ変換で queue に載せる。** tool 結果と同時に届いた user の text と画像は、turn と同じ規則（隣り合う text は空行で結合、画像で区切る、空白だけの text は block にしない）で ordered blocks にし、`queue_input_blocks` で `priority: "next"` として結果の解放より前に enqueue する。bridge は書込み完了を待ってから次の frame（tool 結果）を処理する。結果の後ろに入力が来る順序、空入力、運べない画像（base64 不正・MIME／データ欠落・上限超過）は `convert::plan` の段階で拒否するので、結果も入力も SDK に渡らない（mock への Messages 増加 0）。
- **受領と観測を同じ UUID で返す。** bridge は queue 入力にも UUID を付け、CLI の replay を受けた時点で、画像を含む入力は `input_observed`、続けて `input_consumed` を返す（同じ replay の同じ UUID。観測を先に返すので、host が taken を見た時点で記録は揃っている）。host は turn と同じ `ProviderUserImageDelivery` に、位置・MIME・bytes（host／bridge／CLI replay）を記録し、永続する。
- **画像として無効な入力は送信前に拒否する（検査の定義）。** user 入力（turn と queue）の画像は、MIME が `image/png`・`image/jpeg`・`image/gif`・`image/webp` のいずれかと完全一致し、base64 を復号した bytes が**宣言された MIME の形式として** `image` crate で復号できること（形式は bytes から推測しない）を `check_user_input` が確かめる。復号の上限は辺 8000 px・確保 256 MiB（host の画像 tool の上限と同じ）。**上限を超える画像は復号せず、ヘッダー検査（その形式の解析と寸法の取得）だけで通す**ので、host が受け付ける画像の上限（RB-7）は変わらない。空白だけの MIME、base64 としては正しい非画像、署名だけで本体のない／本体が壊れたデータ、MIME と形式の不一致は `convert::plan` で拒否され、結果も入力も SDK に渡らない。送る bytes は変えず、新しい byte 上限も足さない。tool 結果の画像（host 自身の出力）にはこの検査をかけない。検査は 1 request で数回走る（`convert` と `input_frames`）。試験用の 3.9 MB の PNG（1024x1270）の復号は約 8 ms。
- **保証する範囲。** host の検査で落ちた入力については、bridge への frame、MCP の応答（result も error も）、Messages の増加がすべて 0。**検査を通った後に CLI や API の側で拒否されるものは 1b-Q の対象外**（その場合、CLI が待つ tool 結果は解放済みになりうる）。
- **許容する差。** wire では CLI が text を「ユーザーが作業中に送ったメッセージ」の枠にまとめ、画像はその後ろに置く。大画像は CLI が JPEG に再符号化する。どちらも host の記録・原本は元のまま。tool 画像は元 ID の結果内にとどまる。
- **protocol version 5 → 7。** frame の形は同じだが、queue 入力の画像にも `input_observed` を返すことを core が前提にするため、Rust `protocol.rs` と Node `frames.mjs` を対で 7 にした（6 は #1457 の `start.system_snapshot` が使う。番号は統合時に整合させる）。1b-N の bridge（protocol 5）は handshake で `start` を送る前に拒否される。保存 binding の protocol 番号だけが古い場合の resume は変えていない。
- **試験。** 単体：`convert`（text/image/text の queue 化、画像単独、結果より前の入力、運べない画像・空白だけ）。E2E（`claude_agent_sdk_boundary`）：`host_ingress_delivers_queued_user_images_at_once_in_the_host_order`、`host_ingress_queued_large_png_reaches_the_bridge_unchanged_and_the_replay_matches_the_wire`、`host_provider_refuses_an_invalid_queued_image_before_releasing_the_result`（旧 `host_provider_refuses_a_queued_user_image_before_releasing_the_result` を置換。base64 不正・非画像・空白 MIME・署名は正しいが本体が壊れた PNG の 4 通りを run ごとに検査し、mock への Messages 増加 0、session 回収後も結果・入力の文言が wire にないこと、MCP server が call を受け取り応答（result も error も）を返していないことを観測で確かめる）。単体：`protocol::what_the_user_sent_must_decode_as_the_declared_image_format_and_a_tool_result_is_carried_as_is`（正例は 4 形式の実画像、負例は「署名だけ」「ヘッダーは正しいが本体が壊れている」で、旧来の署名検査なら通ることも同じ試験で示す。上限超過の画像がヘッダー検査だけで通ることも含む）、bridge test（`--run-ignored`）`a_bundle_that_does_not_report_queued_images_protocol_5_is_refused_before_anything_is_sent`。tool call を出した推論 → queue 推論でも `assert_call_then_queue` が wire prefix と入力由来 cache、host の `ToolSpec` 由来の catalog、host が記録した call を照合する。 さらに成功・error・大画像の 3 か所で、観測 bundle が記録した MCP の `tools/list`（空でなく、すべて host の `ToolSpec` 由来の期待値と等しい）、受信した `tools/call`（host が記録した tool-use ID・名前・引数）、返した応答（host が確定した結果の text と `isError`、1 件だけ）を、host 側から作った期待値と照合する。raw SDK 対照 `next_queue_echo_does_not_prove_image_order_on_wire` は残す。

## 1B-b2 PR 4b（cold restart の catalog 変更を同 ID の resume で運ぶ）

- **protocol は 7（1b-Q で上がった値）のまま。** bridge・frame・binding の形は変えず、4a の `system_snapshot:false`（resume のみ）と `transition` をそのまま使う。
- **cold の証拠は、cold の証明に対して消費された事実だけ。** core の起動が cold seal を adopt した後、activation の前に実行する `prepare_planned_component_tool_evidence` が、旧 request（seal 時に保存した入力）と今回の build が送る request を比べ、catalog 差があれば `ConsumeColdTools`（cold boot の証明と seal の revision・digest を伴う書込み）で証拠を一度だけ消費する。runtime はこのとき実際の旧／新 build と SDK 有効 catalog の digest を `RestartFact` に入れ、cold の run の最初の request の境界 `BoundaryFact::Cold` に載せる。provider は `ClaimedBoundary::restart_tool_change`（旧 `planned_tool_change`）で planned と cold を同じ条件（両 build が名指しされ異なる、両 catalog fingerprint と両 digest が空でない）で判定する。何も消費していない cold の既定の事実は何も証明しない。planned の handoff 証拠は cold 側で作らず、偽造もしない。
- **同 catalog・R 後の restart。** catalog が同じなら証拠は境界を作らず、通常の resume。R で運んだ後の再 restart は、binding の `transition` により catalog が同じでも `system_snapshot:false` を使い続けるので、wire と MCP の双方で新 catalog のまま（旧 catalog に戻らず、`transition` も増えず、通知も出ない）。
- **試験（`claude_agent_sdk_restart`）。** 4a の合格線を共有の検査にして planned と cold の両方に適用：`a_cold_boot_onto_another_catalog_resumes_the_same_session_with_the_new_catalog`（b1 の拒否試験 `a_cold_boot_onto_another_catalog_refuses_the_resume_before_anything_is_sent` を成功へ反転）。証拠を消費しない cold の差は引き続き送信前に拒否（`a_cold_boot_onto_another_catalog_without_consumed_evidence_refuses_the_resume`）。R 後の二度目の cold restart（`a_second_cold_boot_after_the_catalog_change_keeps_the_new_catalog`）。同 catalog の cold は通常 resume（`a_cold_boot_with_an_unchanged_catalog_resumes_the_session_and_reuses_the_prefix`）。単体：`only_a_restart_fact_of_another_build_proves_a_tool_change`。
- **host の実入力の検査（R1 指摘）。** 共有検査は wire・MCP に加えて、host が実際に作った入力（runtime が restart 用に保持する `ProviderInput`）を再起動前（O）・境界直後（B）・次の通常ターン（N）で採取し、wire とは別に照合する：`affinity_key` が run のまま不変、profile・protocol・model・各設定が不変、B は O の履歴（call/result は元 ID で一組）の prefix に未回答 turn の返信と新規発言だけを足し、N は B に同様に足し、tool 一覧は順序も含めて `read` の schema だけが新 build のものに変わり N で維持される（`assert_host_inputs`）。

# PR 1C：専用 profile の実認証と公式 egress（offline、実 account なし）

実 account・実 service への接続・認証・推論は一度もしていない。検証は synthetic profile（実行時に作る identifying な token）と、公式 host の代わりに立てる loopback TLS 試験先だけで行った。既定は native のまま。config から live を選ぶ経路はなく（`ProviderBackendConfig::AgentSdk` は offline mock のみ）、live の起動は K11 の個別許可と配線の後。

## 認証面の調査（pinned Claude Code 2.1.329、offline）

方法：同梱 CLI（`sha256 30e2724e…`）の文字列の静的読解と、製品 launcher（bwrap・relay・外向き遮断）での synthetic profile の実行。通信は mock が受けた host・path で確認した。実通信の採取はしていない。

| 項目 | 結果 |
|---|---|
| 読む・書くファイル | `<store>/.credentials.json`（`O_NOFOLLOW` で読み、更新時は mode 0600 で書き戻す）。`<store>` は **`CLAUDE_SECURESTORAGE_CONFIG_DIR`、無ければ `CLAUDE_CONFIG_DIR`**。launcher は前者だけを profile に向け、後者（transcript・`.claude.json`）は run の領域に置く。account は `<config>/.claude.json` の `oauthAccount`。**launcher は何も書かない**：run 側の古い record を（symlink なら link ごと）消し、CLI が起動時に自分の credential で `GET /api/oauth/profile` を引いて record を書く（`profileFetchedAt` 付き）。bridge はその record を、bridge 起動後に書かれ、UUID 2 つが揃う場合に限り proof として `ready` で報告する。 |
| refresh の宛先 | 期限切れの access token を見つけると、CLI は **`POST https://platform.claude.com/v1/oauth/token`**（JSON、`grant_type=refresh_token`）を送る（実測：`platform.claude.com:443` への tunnel 1 本）。その後 `GET api.anthropic.com/api/oauth/profile`（`api.anthropic.com:443`）。必要な宛先はこの 2 つの `host:443` のみ。relay の `EgressPolicy::anthropic_live()` はこの 2 つだけ許す（offline の `anthropic_inference()` は `api.anthropic.com:443` のみのまま）。 |
| 排他 | 更新は `<store>/.oauth_refresh.lock`（proper-lockfile の lock ディレクトリ、stale 60 s、5 s ごとに更新）と、`<store>.lock`（旧 lock、取得に失敗しても続行）で排他する。lock は共有の profile ディレクトリ内にあるので、PID namespace が別でも 2 session は互いに排他される。実測：更新を 1.5 s 遅らせた token 端点に 2 session を同時に起動し、grant は 1 回、古い refresh token の送信は 0（端点が拒否した数 0）、後続 session は先行の rotation を読んで使った。 |
| 失敗時 | refresh が `invalid_grant` で拒否されると、CLI 自身が store の `refreshToken` を空にする（実測：`.credentials.json` が 176 byte に縮む）。当該 profile は公式ログインのやり直しが要る。**同じ profile を使う他の run も、次の引渡しで明示エラーになる**（共有の dead token は分離できない。Q2 の限界）。他の profile は影響を受けない。一時的な失敗（503）では store の refresh token は変わらず、store の中身は lock の一時 entry を除き不変（実測）。**ただし 503 の後の正常な refresh で credential file の世代が変われば、旧世代で照合済みの run は次の引渡しで、同じ store の新世代を照合し直してから続く**（#1607。下の「世代 gate」）。照合できなければ（別 account・非 plan・証明なし・失効）その引渡しは明示停止し、停止した run は再開時に保存 binding と再照合して回復する。 |
| store に現れる entry（実測、名前・種別・mode・nlink・size だけ） | `.credentials.json`：file 0600 nlink 1（176〜265 B）。`.credentials.json.tmp.<8hex>`：file 0600 nlink 1。`.oauth_refresh.lock`：directory 0755 nlink 2（空）。`.oauth_refresh.lock.owner`：file 0644 nlink 1（約 187〜189 B。listing と stat の間に消えることがある）。`.oauth_refresh.lock.owner.tmp.<8hex>`：file 0644 nlink 1。`.storage-write.lock`：directory 0755 nlink 2（空。rotation と invalid_grant で出る）。lock を保持したまま kill すると lock directory と owner が残り（stale 判定は 60 s）、次の CLI が自分で処理する。**host はこれらを消さず、直さない。** |
| 狭い認証面で成立するか | **成立した。** 通常 home・keyring・core socket・workspace は見せず、見せるのは profile の credential store（書込可、`/session/auth`）と run の transcript（別 mount）だけで、4 項目（S4）を満たした。成立しなければここで止める条件だったが、止める理由は見つからなかった。 |

## 起動構成（混ぜない）

- `AuthLaunch::Offline`（dummy credential・loopback mock・`NODE_EXTRA_CA_CERTS`・relay は `api.anthropic.com:443` のみ）と `AuthLaunch::Live`（専用 profile・公式 2 宛先・credential は子の環境にも argv にも frame にも載せない・mock CA なし）の enum。bridge の `start.auth` も閉じた 2 種（`offline_dummy` / `profile`）で、他は protocol 違反。
- 公式 live は `global_only_connector()`（名前解決は host、global でない address は拒否）に結ぶ。TLS と hostname の検証は子の CLI が公開 root で行う。試験先への差替え（`LiveProfile::redirected_to`）は **cargo feature `live-test-endpoints` の下にだけ存在**し、providers の dev-dependency でだけ有効になる（製品 build に無いことを `scripts/check-live-endpoints-absent.sh` が CI で確認）。config 型にも該当項目はない。

## 送信前の照合（S3）

`BridgeSession::start` は `ready` の後、最初の入力（resume・seed の履歴を含む）を渡す前に次を照合する。

- **plan ログインの閉じた規則**（CLI の表示。account の証明ではない）：`tokenSource`・`apiKeySource` が空、`apiProvider` が空か `firstParty`、`subscriptionType` が既知の plan 名。
- **account の証明**：表示ではなく、**CLI が自分の credential（bearer）で `GET api.anthropic.com/api/oauth/profile` を引いた結果**（account UUID・organization UUID）。account の識別子はこの 2 つの digest（`acct-…`）で、保存した binding（resume・seed）または利用者が選んだ account と一致しなければならない。proof が無い（応答なし・TLS 不一致・401・古い record）場合は `AccountNotProven`。
- **有料 overflow の排除**：同じ応答の `has_extra_usage_enabled` が **`false` と示されている**ことを要求する。`true` は `ExtraUsageNotExcluded`。**限界：CLI は応答にこの項目が無いと `false` として記録する**ため、「示されていない」と「off」は CLI の record からは区別できない（実測）。
- **検査した実体**：host は profile の store の dev/inode を `start.auth` で bridge へ渡し、bridge は CLI を起こす前に mount された実体と照合する（不一致は `StoreChanged`）。store は credential と lock だけを置く専用 directory で、他の entry・祖先の差替え・所有者違いは子を起動する前に `ProfileProblem` で拒否する。

いずれも値を含まない固定文の型付き `AuthRefusal` で、その run の起動だけが失敗し、子は回収される。

## 先行観測（R3、offline、synthetic profile、実 account なし）

停止条件（§7-3）に当たるものはなかった。

| 観測 | 結果 |
|---|---|
| bwrap | PATH の bwrap と nix store の 3 build（0.11.2）は `--bind-fd` を持つ。CI の apt 版は未観測。**`--bind-fd` は使わない**（検査した fd を保持し、名前で bind した実体を bridge が CLI 起動前に照合する）。 |
| (a) refresh なしの世代 | 起動前・ready・通常ターン 2 回・tool 往復 1 回の各前後で `.credentials.json` の (dev, ino, ctime 秒/ns, mtime 秒/ns, size) は全て同一（例：dev=66306 ino=18875333 ctime=mtime=1796699142.168295658 size=259 nlink=1 mode 0600）。refresh POST 0、Messages 4、store の listing は `.credentials.json` のみ。 |
| (b) 入力 0 の再起動 | 新規（`resume=false`）と再開（`resume=true`）のそれぞれで、start → ready → 入力なしで kill → 同じ session ID・同じ config dir・同じ `resume` で start → ready に達した。transcript は不変（再開：1 file・16 行・12259 B のまま、新規：なし）、Messages 増分 0。 |
| lock・一時 entry | 上の表のとおり。refresh 中は `.oauth_refresh.lock`・owner・各 tmp が現れ、owner と tmp は listing の後に消えることがある。 |

## store の許可リスト（R3-LOCK）

`auth_store.rs` の `EntryKind` が閉じた集合：上の 6 種の名前（tmp は `<8hex>` の完全一致）だけを許し、各 entry は kind・所有者・mode・nlink・size で判定する（credential は 0600・nlink 1・64 KiB 以下、lock の directory は空で nlink 2・他者書込なし、owner は他者書込なし・4 KiB 以下）。他の名前・`.bak` のような接頭辞だけ一致する名前・内包物・FIFO・symlink・hard link は `ProfileProblem` で起動前に拒否する。listing と stat の間に lock・一時 entry が消えた場合は最大 3 回まで listing し直し、安定しなければ `StoreUnstable`。祖先は plain な絶対 path を no-follow で `/` から辿り、各祖先が自分か root の所有で他者が rename できない directory であることを fd で確かめる（祖先 symlink は `PathNotPlain`、run の領域との重なりは起動前に拒否）。

## 世代 gate（R3-GEN）

世代は `.credentials.json` の (dev, ino, ctime, mtime, size)。host のメモリだけに持ち、frame・binding・永続記録には載せない。

- **gate**：`write_gated` が、認証済みデータ stream（turn・queue した入力・tool result。すべて `send_stream` を通る）の **最初の byte を書く前** に一度だけ世代を比べる。同じなら追加の認証通信は無く、そのまま書く。検査不能は `CredentialGenerationUnverifiable` で、その stream は 0 byte、session は停止して以後も書かない。`reply_tool` は「pending の確認 → encode → gate → pending から外す → write」の順で、gate が拒否した call は pending のまま。gate を通った call は write が失敗しても二度回答されない（`an_answered_call_stays_answered_when_the_write_fails`）。offline に gate はない。
- **世代が変わっていたとき（#1607）**：正常な token 更新でもファイルは変わるので、すぐには拒否せず、その引渡しの中で **同じ store の現在の世代を、起動時と同じ照合にかける**。`BridgeSession::prove_again` が、その run の領域の下の別の領域（`v/`）に、会話も transcript も持たない Claude Code をもう一つ起動する（同じ隔離・relay・ledger・起動期限、`stopping_on_refresh`）。この CLI が現在の credential file の bearer で `GET /api/oauth/profile` を引き、bridge が `ready` で報告する proof を、期待 account・plan 種別・Extra Usage の規則に照らす（`LiveProfile::verify`）。入力は一切送らないので `/v1/messages` には届かない。照合した CLI は確認付きで回収し、領域を消す。照合は session が保持している **固定済みの store（fd）** の上で行い（path を開き直さない。path に別 directory があれば `StoreChanged`）、照合した世代が変化を検知した世代 `detected` と同じでなければ受理しない。その後 **同じ fd で世代を再検査**し、`detected` のままなら session のメモリ内の世代だけを更新して元の stream を一度だけ書く。再検査と write の間に await はない。照合中にまた変われば（照合用の CLI の起動中に変わる場合も、再検査で変わっていた場合も）`CredentialGenerationChanged`、1 引渡しにつき再照合は 1 回で、再変更は追わない。照合に失敗すればその型付き拒否（`AccountMismatch`・`NotPlanLogin`・`AccountNotProven`・`ExtraUsageNotExcluded`、起動や回収の失敗は `CredentialGenerationUnverifiable`）で、stream は 0 byte、session は停止する。引渡しが取り消されたときは何も書かれておらず、session は停止せず、次の引渡しでもう一度照合する。`stopping_on_refresh` の launch（段階 2 の測定）は照合し直さず、従来どおり `CredentialGenerationChanged` で止める。
- **常駐 CLI がどの bearer を送るか**：pin（Claude Code 2.1.329）の常駐 CLI は、credential file の mtime が変わると次の要求の前に読み直し、**profile を引き直さず**、新しい bearer で Messages を送る（旧 bearer が service でまだ有効でも新しい方を送る。offline の mock での観測：`a_credential_rotated_by_another_run_is_shown_again_and_the_run_goes_on`）。照合用の CLI が引いた profile の bearer と、次の Messages の bearer が同じであることはこの観測と最終の世代再検査に依る（検査と CLI の読込は原子的ではない：下の限界）。
- **wire の catalog の順序**：pin した CLI は MCP tool を**名前順**で service に送る（実測：`zeta_lookup`、`alpha_read` の順で宣言した tool は `alpha_read`、`zeta_lookup` の順で届く。bridge の `mcp.mjs` は宣言順を保っている）。再照合より前からある固定の変換で、名前順は安定しているので prefix も保たれる。`a_credential_rotated_by_another_run_is_shown_again_and_the_run_goes_on` は、この順序（完全な MCP 名・description・schema）が t1・t2・t3 で変わらないことを検査する。
- **内部再起動**：起動中に世代が変わった（refresh が走った）場合だけ、入力を渡す前に旧 tree を回収してから 1 回だけ起動し直す。2 回目も変われば `CredentialGenerationChanged`、世代を判定できなければ `CredentialGenerationUnverifiable`。旧 tree の消滅を確認できなければ再起動しない。

## 限界

### 本人決定

- `question-8619ed6c6eb94274786d1d7d0cc89907-0`（A）：CLI は応答の `has_extra_usage_enabled` 欠落を `false` にする。ready の `false` は、項目が実在して off だった証拠ではない。段階 2 の K11 依頼の先頭に「推論を送らず ready まで起動し、実応答に項目が実在することを確認する」手順を含め、項目がなければ live を止める。
- `question-8619ed6c6eb94274786d1d7d0cc89907-1`（A）：profile が失効したら、同じ profile の run はすべて明示エラーで止まる（再ログインで回復）。
- `question-b12212a426cd9a1b08182e77d2ff4b36-0`（A）：専用 store は 1 directory = 1 account。切り替えるときは別 directory を作る。
- `question-b12212a426cd9a1b08182e77d2ff4b36-1`（A）：世代検査は引渡し直前の metadata 比較で、CLI の再読込と原子的ではない。(1) 照合を通って送信済み・応答待ちの間の差替えは取り戻せず、次の引渡し前に止める。(2) 正常な token 更新は、引渡しの前に新世代を照合し直して続ける（#1607）。照合できないときは明示停止し、再開時に再照合する。

### plan-review で確定した設計上の限界（本人決定ではない）

- Q1 の確認手段：ready の `false` では項目の実在を確かめられない。許可範囲内で正規化前の存在を確認する方法がない場合も live を止める。K11 の依頼に確認方法と非推論通信を含め、raw 通信・token は採取しない。K11 の上限・K20 は不変。
- store の許可リストは検査時の entry の判定で、本人と pinned CLI が書ける store の内容を以後も不変にする snapshot ではない。
- 世代の metadata の一致は token 本文の同一性の証明ではない。**同じ inode に同じサイズで書き換えられ、ctime と mtime の両方が filesystem の同じ timestamp の刻みに収まれば、5 項目が全て一致し、検知できない。**
- 503 と Q4(2)：503 自体は shared refresh token を失効させない。その後の正常な refresh で世代が変われば、旧世代の run は次の引渡しで新世代を照合し直して続く（照合できなければ明示停止し、再開時の再照合で回復する）。恒久失効は同 profile の再ログインが必要で、別 profile は影響を受けない。
- store の実体：検査した directory の fd を保持し、名前で bind した実体の dev/inode を bridge が CLI 起動前に照合する。違う実体では CLI を一度も起動せず（`StoreChanged`、試験先への HTTP 0、tree を回収）、照合前の namespace に別実体が一瞬も mount されないことまでは保証しない。照合より前に bridge は auth dir の中身を読まない。
- 診断：1C は launcher の実 IPC frame の bytes・エラー表示・保持 stderr・障害後の run 領域までを検証し、製品 client は offline のまま。live を製品 client に結ぶ PR では、synthetic profile で製品経路を通し、401・異常終了時の実 ToolResult と履歴、lead・user の表示、ログ・永続診断を検査するまで live を有効にしない。1C の試験で代用しない。なお CLI 自身の transcript 副本（run 領域）には service の error 本文が残る（token ではない。SDK の副本で host は書き換えない）。
- 「全時点の account 固定」「追加課金ゼロの実証」「製品 E2E の完了」とは言わない。

## 試験

`crates/providers/tests/claude_agent_sdk_profile.rs`（非 ignored、cache gate の filter に追加）と `sandbox` の単体。

| 完了条件 | 実装 | 試験 |
|---|---|---|
| offline／live を混ぜない | `session.rs::AuthLaunch`、`bridge.mjs` の `start.auth` | `the_launch_shapes_do_not_mix` |
| 認証面は transcript 領域と別 mount | `inference.rs::with_auth_dir`、`CLAUDE_SECURESTORAGE_CONFIG_DIR` | `an_expired_profile_is_refreshed_through_the_official_hosts_and_infers`、`the_auth_dir_is_a_mount_of_its_own_and_never_overlaps_the_transcript_area` |
| S3 bearer に結び付いた account の照合（表示と bearer の不一致を含む）／plan 以外／欠落で 0 件 | `auth.rs`（`verify`・`classify`・`LiveProfile::pin`・`begin_attempt`）、`redact.mjs::accountProof` | `a_profile_signed_in_again_as_another_account_sends_nothing`、`a_login_that_is_not_a_plan_login_sends_nothing`、`an_unusable_profile_refuses_before_anything_starts`、`a_resumed_session_is_matched_against_the_saved_binding_first`（resume と seed） |
| 有料 overflow を推論前に拒否 | `auth.rs::verify`（`ExtraUsageNotExcluded`） | `overflow_or_an_unproven_account_is_refused_before_any_input` |
| S4 ① 期限切れから 2 session | 共有 profile dir の CLI lock | `two_sessions_of_one_expired_profile_start_together_and_a_third_follows` |
| S4 ② その後の新 session | 同上 | 同上（3 本目） |
| S4 ③ 終端・thread 削除・異常終了後も残る | profile は run の領域の外。製品の回収経路（`retire`・guard の kill/reap・`RunDir::reclaim`） | `the_profile_outlives_a_run_end_a_crash_and_a_thread_deletion`（隣接 run が続く）、`ending_a_run_never_reaches_the_profile_beside_it`（store.rs） |
| S4 ④ 更新失敗は当該 run のみ（別 profile）／同一 profile では限界 | 起動前の照合 | `a_failed_refresh_stops_that_run_only`、`a_dead_refresh_token_is_explicit_for_every_run_of_that_profile_only`、`a_transient_refresh_failure_leaves_the_profile_usable` |
| 公式 2 宛先のみ | `egress.rs::anthropic_live`、`allowed_destinations` | `the_live_policy_tunnels_the_two_official_hosts_and_refuses_everything_else`、`the_inference_policy_does_not_reach_the_refresh_host` |
| TLS／hostname 検証（2 host を別々に）・relay 欠落 | 子の CLI（mock CA は試験 feature のみ） | `a_certificate_for_another_name_is_not_accepted`、`each_official_host_is_checked_for_its_own_name`、`a_live_launch_without_its_relay_is_refused_and_spawns_nothing` |
| D1 検査した実体 | `pinned.rs`・`auth_store.rs::PreparedStore`、`bridge.mjs`（`auth_store_changed`） | `a_store_swapped_before_the_mount_never_starts_claude_code`、`a_store_that_overlaps_the_run_is_refused_before_anything_starts` |
| D2 許可リスト | `auth_store.rs::{EntryKind,judge}` | `an_unusable_profile_refuses_before_anything_starts`（祖先 symlink・hard link・接頭辞だけの名前・lock の内包物・FIFO・directory など）、単体 `only_the_observed_names_are_known`・`each_entry_is_judged_on_kind_owner_mode_links_and_size` |
| L1／L2 lock | 同上（host は消さない） | `a_second_session_passes_the_check_while_the_first_holds_the_refresh_lock`、`a_lock_left_by_a_dead_holder_is_neither_refused_nor_removed_by_the_host` |
| G0〜G3 世代 gate・内部再起動 | `session.rs::{start,credential_gate,write_gated}` | `a_start_is_repeated_once_when_the_credential_changed_under_it`、`a_credential_that_changes_after_ready_stops_the_first_input_and_each_later_one`、`a_credential_that_changes_between_turns_stops_the_next_turn`、`only_a_change_of_the_credential_file_is_a_new_generation`、`a_credential_that_cannot_be_judged_stops_the_start_and_each_input`、`a_queued_input_is_checked_against_the_credential_too`、`a_tool_result_is_checked_against_the_credential_too`、単体 `every_property_of_a_generation_matters`、#1607：`a_credential_rotated_by_another_run_is_shown_again_and_the_run_goes_on`、`a_credential_the_session_refreshed_itself_is_shown_again_for_the_next_input`、`two_runs_of_one_profile_each_follow_one_rotation`、`a_rotation_is_followed_wherever_an_input_is_handed_over`、`a_rotated_credential_that_cannot_be_accepted_stops_that_run_only`、`a_hand_over_cancelled_during_the_check_writes_nothing_and_checks_again_when_repeated`、`a_launch_that_stops_on_a_refresh_does_not_check_a_changed_credential_again`、`a_changed_credential_is_checked_over_the_store_the_session_holds`（正常更新の前後で SDK session・送信済みの会話の prefix・順序付き catalog・instructions が変わらず、入力由来の mock の cache が再利用されることは `assert_wire_preserved`） |
| G3b 回答済みの call | `session.rs::reply_tool` | `an_answered_call_stays_answered_when_the_write_fails` |
| N／R／P 診断（実 IPC・実 stderr・障害後の run 領域） | `redact.mjs`、`session.rs`（`keep_stderr`） | `a_cli_stderr_reaches_the_pipe_offline_and_never_live`（N）、`a_bridge_stderr_reaches_the_end_of_the_pipe_offline_and_never_live`（R）、`a_failed_turn_and_a_dead_child_report_closed_reasons_only`（P：401 の後と kill の後に、run 領域・profile の store・pipe の生 bytes（両方向、tee の fixture）を全件走査し、token の hit 0。store は credential file だけが持つ。401 の後は子の `/work`・`/tmp`・`/home` も走査。列挙・型取得・読込のどれかが失敗したら試験が失敗し、symlink はたどらない。走査自体の試験 `the_scan_of_a_tree_fails_on_what_it_cannot_see_and_does_not_follow_links`。CLI の transcript `.jsonl` に service の error 本文が残る件は別記録） |
| 秘密・診断 | bridge の `redact.mjs`（fatal・turn error・stderr diag）、stderr 非保持 | `no_token_appears_in_argv_environment_frames_stderr_or_the_run_copy`、`a_failed_turn_and_a_dead_child_report_closed_reasons_only`、bridge の `test/redact.test.mjs`（CLI の stderr ring・unanswered call の identifying marker） |
| `live-test-endpoints` が製品 build に無い | `scripts/check-live-endpoints-absent.sh`（CI） | 同 script の `--self-test` |

未許可宛先・直接接続・中継欠落は 1A-ii の隔離（`Isolation`：`lo` のみ・直接接続は `ENETUNREACH`、bridge の起動時 self-check）と relay の exact 照合を live でも同じ経路で使う（`an_expired_profile…` が `isolation` を再確認）。

# 段階 2 準備 PR：live 構成の製品配線と測定 harness（offline、実 account なし）

実接続・ログインはしない。live 開始条件 6 項目のうち、この PR が満たすのは 1（受入後）だけ。

## 決定（本人回答 `question-b0b48d7dd6554d6b6fd3b916ae4e0fc8-0/-1/-2` はいずれも A、lead の解釈 `question-1b59c83ba9e2b4030df98c7717ca9c43-0`）

- Extra Usage は K11 許可時に本人が契約画面で off を確認する。プログラムからの確認通信・probe・追加 GET・製品 env の緩和はしない（上の「限界／本人決定」の `question-8619ed…-0` の「ready まで起動して実在を確認する」手順は、この決定で置き換わる。起動時の `Some(false)` 以外の拒否は残す）。
- 事前 token 計数はしない。cache の判定は固定 fixture と各 call の実 usage だけで行う（`measure/judge.rs`）。
- W0 は固定 fixture の確認だけ。`crates/providers/tests/claude_agent_sdk_profile.rs::the_fixture_pair_differs_on_the_wire_only_in_the_billing_header_the_markers_and_metadata` が、A1/B1 の wire 本文の差が billing header・識別子の並び順・`metadata.user_id` だけであること、instructions・tools・reminder が同一であること、A2/B2 の最初の message が A1/B1 のままであること、`cache_control` の位置が製品のままであることを確認する。

## 内部再送の抑止（K11：1 許可 = 1 上流試行）

bridge が CLI に渡す env（`bridge.mjs::NO_INTERNAL_RETRY_ENV`）：`CLAUDE_CODE_MAX_RETRIES=0`、`CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK=1`、`CLAUDE_CODE_NONSTREAMING_TIMEOUT_RETRIES=0`、`CLAUDE_CODE_NO_MODEL_FALLBACK=1`、`CLAUDE_CODE_DISABLE_MODEL_ACCESS_FALLBACK=1`、`CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK=1`、`CLAUDE_CODE_DISABLE_REFUSAL_RETRY=1`。

| 応答（製品 client・live 構成・mock） | 上流到着 | 試験 |
|---|---|---|
| 429、500、529、400、応答前の切断、stream 途中の切断 | 1（待機 6 秒後も 1） | `claude_agent_sdk_stage2` の `a_429_is_not_sent_again` ほか 5 件 |
| tool 呼出しの応答 | 1（ToolResult を含む要求なし、host に batch が渡る） | `a_tool_call_is_handed_to_the_host_and_nothing_more_is_sent` |
| 認証拒否（401）が全回続く対照 | **3**（この対照では 3 件すべてが拒否され、token 更新 1 回、session は止まる。mock の到着数で境界ちょうど 3。実サービスでの到着数は host から見えない） | `a_refused_credential_costs_at_most_three_refused_arrivals`、`a_refused_credential_through_the_product_client_ends_the_measurement_and_its_resends_are_counted_apart`、`a_refusal_of_both_parallel_sides_costs_at_most_six_refused_arrivals_and_ends_it` |
| 認証拒否（401）を CLI が回復する対照（初回だけ 401、refresh 後は成功） | 2（拒否 1＋成功 1。host は CLI の型付きの通知 `api_retry`（`error_status` 401）で拒否を観測し、成功しても測定全体を止める） | `a_refusal_the_cli_recovered_from_ends_the_measurement_and_a_later_success_does_not_undo_it`、`rehearsal::a_refusal_the_cli_recovered_from_still_ends_everything` |

実測した既定 env では 5xx/529 が 60 秒に 7 件以上再送され、`MAX_RETRIES=0` だけでは切断が非 stream の再送を起こした（これが 7 変数を揃える理由）。

**既知の限界：401 は env で止められない。** CLI は 401 を受けると token を 1 回 refresh し（`platform.claude.com` への POST 1 件、profile の再取得）、同じ要求を最大 2 回再送する。全回拒否した offline の対照では、到着はすべて拒否され推論にならず、1 許可につき上流の `/v1/messages` 到着は 3 件だった（回復する 401 では、拒否 1 件のあと成功する）。**数え方（lead の判断 `question-db5c1ccb10e302b19dfe1f3fa41240ca-0` の案 A。本人の承認は K11 の依頼で得る予定で、まだ得ていない）：** 上限の 6 件（native 比較を含めて 10 件）は「サービスが処理した推論の試行」で、送信前の予約は 1 送信につき 1 件（並列は 2 件）。401 で拒否されて届いた CLI の再送は推論の試行ではなく、別に記録する。記録するのは次の 3 つで、混ぜない：①host が確認した拒否（`refusals_confirmed`：呼出しが 401 で失敗したか、CLI が 401 を通知して再送した）、②実際の到着数（host からは見えない。個票の `arrivals_observed` は常に null で、数えられるのは mock 側だけ）、③pinned 構成で見込まれる再送の最大（`resends_max_expected`、拒否 1 件につき 2。実績ではない）。401 が 1 回でも確認できたら（最終の失敗でも、CLI が再送して成功した場合でも）測定全体を止め、成功しても解除しない。以後は並列・native を含めて新しい送信も新しい試行もない。並列の片方が 401 でも、もう片方が送信済みなら分母に残る。401 で届く上限（pinned 構成の見込みの最大）は、直列の 1 送信で 3 件（初回 1＋再送 2）、並列の両側で 6 件（再送は 4）。`REFUSED_CREDENTIAL_RESENDS` = 2、`MAX_REFUSED_ARRIVALS` = 6。K11 の依頼文の見込み欄・件数欄に、この数え方を本人の承認事項として書く。

## 停止信号（bridge → host → harness）

protocol 9。`signals.mjs` が、`rate_limit_event` の `isUsingOverage`・`overageInUse`・`overageEnabled`・`overageStatus`、`system/api_retry` の件数、`result.usage` の各 count、`result.modelUsage` のモデル別 count を、bool・閉じた語・数値だけにして送る（自由文・SDK message 全体は渡さない）。値が来なかった項目は `null`（未観測）で、false や 0 にしない。`subscribe_signals()` で受ける。

- **CLI は overage の header が無くても `isUsingOverage: false` を出す**（`a_service_that_reports_no_overage_leaves_the_fields_but_the_cli_default_unobserved`）。この false は off の証拠ではないので、harness は `true`、`overage_in_use`/`overage_enabled` の true、`allowed`・`allowed_warning`・未知の `overage_status` を停止とし、false と `rejected` では止まらない。
- 製品の env では CLI は再送しないので `api_retry` は出ない。受信すれば停止（`measure/stop.rs`）。frame の変換は JS（`test/signals.test.mjs`）と Rust（`signals.rs` の試験）で確認する。live では「来なかった」は「無かった」ではない。

## 全上流要求の棚卸し（offline mock、製品 client、live 構成）

| 構成 | 要求（method host path） | 件数 |
|---|---|---|
| SDK 起動 1 回（fresh 認証） | `GET api.anthropic.com /api/oauth/profile` | 1 |
| SDK の 1 turn | `POST api.anthropic.com /v1/messages` | 1 |
| SDK の起動（期限切れ認証。K11 では fresh が前提で、refresh が要れば停止） | profile 3、`POST platform.claude.com /v1/oauth/token` 1、turn ごとの messages | 3 / 1 / turn |
| 組織 settings・policy limits・その他の非必須通信 | 製品 env（`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`）では**要求されない**ので、応答（本文あり・`{}`・404）に依らず 0 | 0 |
| native（fresh 認証） | `POST /v1/messages` | 1 / turn |
| 401 | 上記 | messages 最大 3 |

試験：`the_requests_of_a_start_and_of_each_turn_are_all_accounted_for`、`an_expired_credential_adds_exactly_one_token_refresh`、routing の `the_native_client_sends_one_messages_request_per_turn_and_nothing_else`。live で数えられるのは宛先（`api.anthropic.com:443`・`platform.claude.com:443`）と推論試行数で、全 HTTP 件数は TLS を復号しないので数えられない。

## 測定 harness（`measure/`、`examples/sdk_stage2_measure.rs`）

`Start`（K11 の question ID・store・期待 account・Extra Usage off の確認・sheet の場所・窓）が揃わなければ何も起動しない。実行は example だけで、CI では build されるだけで走らない。事前予約（件数・時間・入力 bytes・出力 tokens、並列は 2 件同時。入力 bytes は送信前の上限で、入力 token の事前計数はなく、24,576 tokens/call とその 6（native 込み 10）件分は実 usage が分かってからの事後の停止線）、送信の前後の追記（本人領域の private directory、store・transcript・tmp の外、既存ならば拒否）、判定（`judge.rs`：T_A = T_B、S ≠ 0、S・R_A が各 `T − 32` 未満、A2・B2 が各 `T − 32` 以上かつ自分の識別子）、やり直し 1 回（K11 に含まれ、SDK 4 件分と時間が残るとき。やり直しの前に旧組を run 単位で終了し、各 run の退役の結果（session の process tree を消滅まで確認した `Retired`、確認できなかった `RetireError`）を呼出し元まで受け取る。session の表が空であることは確認ではない。片方でも未確認なら新しい組を起動せず、作業領域も残す。終了時も全 session について同じ結果を受け取ってから作業領域を消す。確認できなければ「未確認」と報告する）を持つ。窓（20 分）は最初の公式接続（今回のための login を含む）から数え（`Start.began_at`、example の `window_began_unix_secs`）、起動・送信・待機のどれも期限を越えない。越えた呼出しは成否不明で分母に残る。並列は、host の送信と受信の時刻（host の待ち時間を含む「host 区間」）を sheet に残すが、合格判定には使わない。並列の個票は「完了」「非混線」「上流の重なり」を分け、上流の重なり（サービスが 2 件を同時に処理したか）は、送ったが裏付けとなる観測がないので常に「未確認」（送っていなければ「未測定」）。製品経路の mock 試験で確かめるのは、先着側の応答を保留しても他方の要求が mock に届くこと（host が両方を送ること）だけで、実サービスの処理は言えない。**したがって live の並列は「完了 2/2・非混線・上流の重なり未確認」としか書けず、PR3 条件の「並列 2/2」をそのまま満たすとは言えない（条件の扱いは測定前に本人へ戻す事項）。** 信号は成否にかかわらず、観測した型付きの値（明示的な false／0 は値、届かなかった項目は null、CLI が補う `is_using_overage: false` は値に数えない）と未観測の項目を別々に記録し、CLI が補う `is_using_overage: false` は観測に数えない。通常枠の `allowed_warning`（未知の status を含む）は既定では単独で停止する。start file の `"quota_warning": "record"`（本人がその測定について明示的に選んだときだけ）では、通常枠（`five_hour`・`seven_day`・`seven_day_opus`・`seven_day_sonnet`）と確認できた `allowed_warning` に限り記録して続行し、overage 枠・`seven_day_overage_included`・窓の名前がない／未知の警告は選択にかかわらず停止し、429・窓の `rejected`・未知の status・overage の各兆候・再送の通知は選択の有無にかかわらず停止する（overage の `rejected` は止まらない）。CLI は窓の status を、header の `unified-status`（`allowed_warning` は `allowed` に畳まれる）ではなく、窓ごとの `…-{5h,7d,7d_oi,overage}-surpassed-threshold` header（サービス側の閾値）か、CLI 自身の推定（5h は使用率 ≥ 0.9 かつ経過 ≤ 72 %、7d は ≥ 0.75/≤ 60 %・≥ 0.5/≤ 35 %・≥ 0.25/≤ 15 %）から作る。個票には警告の窓（`quota_window`。既知の窓名だけを書き、それ以外の文字列は `other`）・使用率（`quota_utilization`）・reset（`quota_resets_at`）を残す。窓の通知は窓が変わったときだけ出るので、follow-up で出ない場合は未観測である。測定の起動は `SdkLaunch::LiveMeasured`（資格情報が起動中に更新されたら、入力を渡す前に停止し、製品の 1 回の再起動はしない）。
**native 比較はこの PR では配線していない。** example は native を含む start file を拒否する。native 比較を許可する場合は、別の PR で native の driver を配線して予行することが先に要る（harness の native 分岐は rehearsal で検証済みで、停止後に native への到着が 0 であることを各停止で確認している）。TTFT の判定は、測定前に決めた扱い（同条件の既存値／免除／PR3 保留）に従う。

試験（`measure/rehearsal.rs`、製品 client を通すもの `claude_agent_sdk_stage2` の harness 系）：総入力不一致・`S=0`・等号で follow-up 0、1 token 不足・429・成否不明・混線で以後 0（やり直しを含む）、2 回目の判定不能で終了、byte 超過・usage 欠落・入力線で送信 0、停止後に native 0（native を許可して driver を渡した状態の 4 通りを含む）、並列で送信済みの片側が分母に残る、sheet の前後追記と、書けなければ送らない、期限での打切り、やり直し前の旧組の回収、並列の重なり、未観測の項目別記録。

## 測定 harness の起動手順、失敗の記録、起動前のローカル確認

最初の実測（1 件目の呼出しが 190 ms で `Failed(None)`、公式には何も届いていない）の原因は、実測の起動形態の `TMPDIR`（約 70 バイト）の下に作った session 領域では、中継の unix socket のパスが上限（107 バイト）を超え、子プロセスを作る前に失敗したことだった。測定票は失敗の種類を残さなかった（`Failed(None)`）。これを受けて次を定めた。

- **起動**：process guard の helper bundle（`EVORCH_PROCESS_GUARD_BUNDLE`、`guard-bundle.json` の絶対パス）を環境に持たせて起動する。`.agents/skills/sandbox-build/scripts/with-dev-env.sh cargo run -p providers --example sdk_stage2_measure -- <start.json>`（build 済みの binary も `with-dev-env.sh` 経由で起動するか、`scripts/guard-artifact.sh prepare` が作った bundle を export してから起動する）。無ければ bwrap の探索の前にどの子も起動できない。
- **作業領域**：example は `TMPDIR` に従わず、短い固定の基底（`$XDG_RUNTIME_DIR/evorch-s2`、無ければ `/tmp/evorch-s2`、0700、自分の所有。symlink・他者所有・開放された既存はそのまま使わず拒否）を使い、その下に**起動ごとに排他的に作る専用ディレクトリ**（`<pid>-<秒>-<連番>`、既存の名前は使わない）を置いて、session の scratch と run の永続領域（`runs`）の両方をそこに分ける（`measure/workdir.rs`）。別の起動と path を共有しないので、後発の起動の終了処理が先行の起動の transcript・binding を消すことはない。終了で消すのはこの専用ディレクトリだけ。socket 長の確認はその実際の path で行う。
- **起動前のローカル確認**：`Start::arm` の後、最初の予約の前に、harness が各 backend の `preflight` を呼ぶ（SDK は `local_preflight`）。見るのはローカルだけ（送信なし、profile の読取りなし）：session 領域の下で最長の名前の中継 socket が bind できること、guard bundle が開けること、bubblewrap があり probe が通ること、bundle の CLI hash。1 つでも欠ければ予約も送信も 0 で `LocalCheck(<語>)` として終了し、測定票には `preflight`（`passed`・`problem`）が残る。この場合も測定票は作られているので、同じ question での再起動には、人がその測定票を退避する必要がある（測定は 1 回、既存の測定票は拒否される）。
- **失敗の記録**：各呼出しの結果に `failure_class`（`request`、`transport`、`timeout`、`http`、`rate_limited` ほか。閉じた語）と、起動で失敗した場合の `launch_failure`（`spawn`、`sandbox`、`bundle`、`credential_check`、`startup` ほか。閉じた語）を書く。error の本文は書かない（K9）。
- **`failed_not_sent`**：起動が失敗し、かつその起動が bridge の子プロセスの spawn を**試みる前**に失敗したことが確実な場合の結果（socket・ディレクトリ・bundle・store・sandbox の準備の失敗）。送信は起き得ないが、予約した試行は戻さない（`failed`・`unknown` と同じ扱い）。spawn を試みた後の失敗は、spawn 自体が error を返した場合（exec が確認された後に監視の初期化が失敗する場合は `LaunchCleanupUnconfirmed` で、子が実在し得る）も、起動後の account 照合の拒否などの場合も、`not_sent` にせず `unknown` のまま、種類だけを書く。spawn を試みる直前に host が記録するので、spawn の error の種類には依存しない。
- **起動に失敗した run の回収**：子プロセスが起動した後に起動が拒否された run は、host が kill して reap を待つ（guard）だけで、tree の消滅を観測した記録（`retire`）は残らないため、run の終了で「未確認」と返る。これは設計どおりの保守的な判定で（`a_run_is_confirmed_gone_only_by_a_retirement_or_by_a_launch_that_spawned_nothing` が固定している）、閉じた上流の再現に限らず、account 不一致でも同じ。実際には子プロセスが残らないことを確認した上で、この PR は挙動を変えない。

## 製品経路の診断（R3-DIAG-6）

`claude_agent_sdk_diagnostics`（stand-in の CLI・bridge で identifying な値を実 stderr に出し、製品 client から送る。pipe の両方向の生 bytes を tee で残し、run 領域を全件走査）。offline を陽性対照に、live では error 表示・ログ・応答・mock に届いた要求（ToolResult を含む）・run 領域・pipe 両方向のどこにも値がない。CLI の transcript 副本に service の error 本文が残る件は既知の限界として別に出す（host が表示・保持する場所ではない）。**未検査：** 診断の `shown` は試験内で provider の応答・エラーを文字列にしたもので、実際の lead/user の表示や保存済みの host 履歴を読み戻したものではない（それらは runtime・UI の経路にあり、この PR の範囲では合成 marker で点検していない）。漏えいを確認したものではなく、確認していない箇所として残す。

# Sign-in（managed profile のサインイン。offline、loopback TLS の stand-in、実 account なし）

pin した Claude Code 2.1.329 の `auth login --claudeai` を、製品と同じ bwrap・中継・ledger の中で起動し、二つの公式 host（`claude.com`、`platform.claude.com`、`api.anthropic.com`）の stand-in に向けて通した記録。証拠は `crates/providers/tests/claude_agent_sdk_sign_in.rs`（`the_login_signs_in_over_the_product_sandbox_and_relay`、`the_models_of_a_sign_in_are_ids_of_the_claude_family_without_repeats`）。再現: `EVORCH_CLAUDE_AGENT_SDK_BUNDLE=$(nix build .#claude-agent-sdk-bridge --print-out-paths) cargo nextest run -p providers --features live-test-endpoints --test claude_agent_sdk_sign_in --no-capture`。**停止条件（TTY が必須、または 2 host 以外の egress が必要）には当たらなかった。**

| ゲート | 結果 |
|---|---|
| G1 URL が出る | 出る。`https://claude.com/cai/oauth/authorize?…`（stdout がパイプでも出る。bridge が閉じた規則で検査して host に渡す） |
| G2 stdin でコードを受ける | 受ける。`code#state` を stdin に書くと CLI が交換する。host が先に `state` を照合するので、別の sign-in のコードは CLI に渡らない |
| G3 接続先 | `platform.claude.com` `POST /v1/oauth/token`、`api.anthropic.com` `GET /api/oauth/profile`、`GET /api/oauth/claude_cli/roles` の 3 要求だけ（2 host）。確認の起動で `GET /api/oauth/profile` が 1 回増える |
| G4 書かれる entry | CLI の store は `.credentials.json` だけ、config dir は `.claude.json` と `backups` |
| G5 終了コード | 成功は 0。交換の失敗は 1。bridge は閉じた 4 語（`signed_in` / `rejected` / `network` / `cli_failed`）にして返し、CLI の文は送らない（400 → `rejected`、接続不能 → `network`） |
| G6 応答の必須項目 | 交換の本文のキーは `client_id`、`code`、`code_verifier`、`grant_type`、`redirect_uri`、`state`。固定値は `grant_type=authorization_code`、`redirect_uri=https://platform.claude.com/oauth/code/callback`、`client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e` |
| G7 TTY | 不要。pipe だけで通る |
| G8 model 一覧 | 確認の起動の `ready.models` は `claude-opus-5-5`、`claude-fable-5-2`、`claude-sonnet-5-5`、`claude-haiku-5-5`（認証なしの scratch の測定と同じ 4 行）。launch の model には CLI が自分で一覧に出す別名（`sonnet`）を使う。host が選んだ model 名を渡すと、CLI がそれを一覧に足す。**参考値（合否には使わない）:** stand-in の `GET /api/claude_code/settings` に `availableModels` を返させても、この確認の起動はその要求を出さず（要求 0）、一覧は変わらなかった。オンラインの組織方針による絞り込みは、この方法では確かめられない（実 account の確認 §7 でも一覧は記録するだけで、絞り込みの有無は主張しない） |

未検証: 実サービスでの交換の応答の形（stand-in は CLI が読む項目だけを返す）、実 account の plan 判定、pin を更新したときの URL と出力の形。pin を更新するたびに G1〜G8 を取り直す。

# Calls outside the catalog (offline, pinned Claude Code 2.1.329, no real account)

What was read and measured for the rejected-batch release of ADR 0048 ("Calls outside the catalog"). Artifacts: CLI SHA-256 `30e2724e…378d6d`, `sdk.mjs` `faae08e9…ade9933`, Node 24.19.0.

**G1 (reading).** The `PostToolBatch` hook has one caller, in the CLI's main loop, after the batch's tool results are written and before the next inference. Paths that end a batch earlier (abort, deferred, `preventContinuation`, a tool that requested the end of the turn, a wakeup with nothing queued) make no inference. A side request before the gate happens only with `CLAUDE_CODE_EMIT_TOOL_USE_SUMMARIES`. The SDK's `handleHookCallbacks` has no timeout of its own.

**Gate behaviour.**

| # | Observation |
|---|---|
| S1 | `settingsHooksOff` is never set (34 reads). |
| S2 | Hooks registered at SDK initialize go to the SDK host's registered hooks, so they run regardless of policy settings. |
| S3 | A spare session (`--await-claim`) is the only other launch mode; neither the SDK args nor the bridge use it. |
| S4 | The SDK launches non-interactively, so the interactive-only paths are not taken. |
| S5 | Bare mode (`CLAUDE_CODE_SIMPLE`, `--bare`) drops the SDK host's hooks and the next inference runs. The bridge refuses both (fixed env allowlist, fixed args, `checkLaunch` on the effective values). |
| S6 | stdin EOF cancels the callback and the next inference runs (6/6). A held batch is therefore never released by closing the CLI's input; retirement during a hold kills first. |
| S7 | A callback that fails with `onFailure: "block"` ends the turn with no further inference (6/6); without it the next inference runs. |
| S8 | A hook timeout ends the turn with an error and no later request (a safety valve, never part of the verdict). |
| S9 | `{}` continues; `{continue:false}` stops. |

**Conditions kept by the bridge (C1–C4).** C1: the matcher sets `onFailure: "block"` and a timeout well above any hold; the callback never rejects by itself (an internal failure kills the session). C2: while holding, the CLI's stdin is never closed. C3: fixed env allowlist and SDK args; every pin bump redoes G1 and the tests below. C4: the decision is made at hook entry from the finalized batch plus the CLI's results, never from a turn result subtype.

**Tests (this PR).** Node: `test/rejection.test.mjs`, `test/mcp.test.mjs` (invalid requests still reach the observer; the decision table accepts only the fixture shapes and rejects each broken check, a mixed batch, a non-object input, an oversized text and a second hook on one batch). Bridge integration, in the product bwrap with the observing bundle (`nix build .#claude-agent-sdk-bridge-mcp-observed`): `crates/providers/tests/claude_agent_sdk_bridge/rejection.rs` — five kinds of outside calls (a bare name with a hint, `Bash`, `Read`, an `mcp__evorch__` name outside the catalog, a two-call batch) are reported equal to the finalized batch with no MCP request and no `ToolCall`; one release gives exactly one more request; input queued during the hold rides on that one request; retire and shutdown during a hold send nothing more; a mixed batch and a failing hook end the session with no further request; host batches pass with one request each; the hello hash names the pinned `sdk.mjs`. Runtime E2E, through the real routing factory and loop: `crates/runtime/tests/claude_agent_sdk_rejection.rs`.

**Pin bump.** Redo the G1 reading, rerun these tests, then update the verified build in `crates/providers/src/provider/claude_agent_sdk/rejection.rs` (`VERIFIED`; a test compares it with `pin.json`).

**Not covered here.** Managed settings delivered by the server (same residual risk as the existing `PostToolUseFailure` gate); the CLI's own transcript copy; bun bytecode is assumed to behave like the bundled source.

## Calls outside the catalog on more requests (#1844)

The host now holds a batch outside the catalog wherever its reading is verified, not only on a live session's turn after a confirmed position: the first request of a new session; the next request after host tool results; a resumed or member-switched session with a confirmed position (turn only); and the first request of a host-summary boundary (compaction, restart reseed), which is released only after its answer is saved and, as a separate write, acknowledged. At most two releases follow each other; the third batch outside the catalog ends the run. The bridge, the protocol and the gate itself are unchanged; the host reads the same report and runs the same checks before the one release.

**What this does not change.** Prevention stays the launch restriction (a fixed catalog and permissions); the gate is a check after the fact. Holding more batches neither widens what the CLI may run nor runs any outside call. The host never writes a result for a call it did not hold: the pair is the CLI's own rejection text. The decision of the gate (which check passed or failed) is lost to redaction in the bridge, so no per-check breakdown is recorded; the host's diagnostic (`ProviderToolOutsideCatalog`) states the closed reason code and the sanitised names only.

**Tests (this PR).** Unit: the hold decision table (`HoldFacts::blocks`, every origin × input × position), name sanitising and the 160-character budget of the provider message (`claude_agent_sdk::client`), the reserved-name batch conversion (`convert`), the runtime's check of tool call IDs the history already used (`sdk_rejection`, `loop_tests`: an SDK answer that repeats a used ID runs nothing and adds nothing; a non-SDK run is unchanged). Bridge integration (`#[ignore]`, observing bundle): `rejection::` a host call and a call outside the catalog in one run reach the host once. Runtime E2E (`claude_agent_sdk_rejection`, `claude_agent_sdk_live_default`, `claude_agent_sdk_restart::completed_batch`). The continuation paths (a new session, after host results, a resumed session, a member switch, a compacted session's B, a restart reseed's B) each use an input-derived mock cache and an independent wire-prefix check (host messages, ordered catalog compared with the host's own tool specs on every `tools/list`, stored pair intact, cache read covering the previous input; the member switch also compares B→F on the host's input alone). The stop paths (the third batch in a row, a repeated call ID, a compacted session's B whose pair is not saved, a restart reseed's B over a changed catalog, redaction on) instead check that nothing was run, released or sent again, and the terminal reason.

# Storage gate on macOS (ADR 0053 D2, step 1; offline, pinned Claude Code 2.1.329, no real account)

**Setup.** The `claude` binary of `@anthropic-ai/claude-agent-sdk-darwin-arm64` 0.3.329 (SHA-256
`8c1729568b19cdadedd0a978bf692f9f279ef554c8a333c4e132b94fd8725550`, checked by the test) runs
directly under a test Seatbelt profile (`sandbox-exec -p`), not yet the product launch: deny by
default; exec of the CLI and the stand-in only; no `mach-lookup` at all; reads of the system
library directories, the CLI, the stand-in and the test CA; read-write on the store, the config
directory, home and a work directory; outbound only to the test's loopback CONNECT proxy, which
tunnels `api.anthropic.com` and `platform.claude.com` to the loopback TLS stand-in of the Linux
sign-in tests (`claude_agent_sdk_bridge/mock.rs`) and refuses other hosts; loopback bind and
inbound for the sign-in listener. The environment is cleared and set to the bridge's login
allowlist, with `PATH` naming only the stand-in's directory. Every token is synthetic and made
when the test runs.

**Stand-in.** `security-standin/security.c`: `find-generic-password` and
`delete-generic-password` exit 44 with the real tool's "could not be found" message; everything
else, `-i` included (its input is drained, up to 1 MiB, and discarded), exits 1. No file, socket,
service or log. The test builds it from source with `/usr/bin/cc`.

**Results (2026-12-22, macOS 26.7.3 arm64, three consecutive runs, 5/5 each).**

| # | Result |
|---|---|
| (a) | `auth login --claudeai` with the code pasted on stdin: exit 0; the store holds only `.credentials.json` (no lock or temporary entry left), mode `0600`, 429 bytes, with the granted refresh token. Destinations asked of the proxy: `platform.claude.com:443` once, `api.anthropic.com:443` twice. |
| (b) | Expired access token, `claude -p`: one refresh, the rotated refresh token is in the file; access token expired again, a second session: a second refresh with the rotated token, no old token sent (refused-token count 0). File 265 bytes; the store holds only `.credentials.json`. |
| (c) | The token endpoint answers `invalid_grant`: the turn fails and the file's `refreshToken` is `""`. |
| (d) | Exec of `/usr/bin/security` under the profile: refused (`execvp ... Operation not permitted`). A diagnostic variant that also allows that exec and read-write on the directory of a test keychain (created, filled and unlocked by the host) still gets "item could not be found": with no Mach service the Security subsystem is unreachable. The host reads the item (positive control). |
| (e) | Without the stand-in (an empty directory on `PATH`): the CLI sends **no** refresh request at all, the turn fails with the stand-in service's 401 for the expired token, and the file is unchanged. This is stronger than D2 point 3 predicted (a refused or skipped write); the stand-in stays. |

**Refined (step 3, from the review of the step-1 PR; three consecutive runs, 5/5 each).** The checks
are tighter; the results did not change.

| # | Result |
|---|---|
| (a)–(c) | A thread lists the store as fast as it can while the CLI writes (5,500 to 27,000 listings a run locally, 17,000 to 92,000 on the CI runner), so entries that come and go are seen. Seen: `.credentials.json`, `.credentials.json.tmp.<8 hex>`, `.storage-write.lock` and, in refresh runs, `.oauth_refresh.lock`, `.oauth_refresh.lock.owner`, `.oauth_refresh.lock.owner.tmp.<8 hex>`: exactly the six shapes the host accepts on Linux (`auth_store.rs`), none only darwin uses. The test fails on any other name, and on any listing that fails (only listings that succeeded are counted). Listing is a sample: an entry shorter-lived than one listing could be missed. |
| (c) | `refreshToken` is the JSON string `""` exactly (a missing or non-string value fails). |
| (d) | Three outcomes told apart: under the profile, `sandbox-exec` reports `execvp() of '/usr/bin/security' failed: Operation not permitted` (`security` never runs); the variant runs `security`, which exits 44 ("item could not be found"); the variant plus `(allow mach-lookup)` reads the item, so the Mach rule alone keeps it closed. |
| (e) | Two sessions on the same store, each: no refresh request, two 401 answers from the service stand-in, every Messages request carrying exactly the expired access token of the profile, turn failed, file unchanged. |

(a) to (c) hold, so the step-1 condition of ADR 0053 is met. The credential sizes stay far below
the roughly 2 KB at which the CLI would pass the credential in the stand-in's argv (D2,
limitation).

**Found for later steps (not decided here).**

- The CLI's temporary root is `CLAUDE_CODE_TMPDIR`, else `/tmp`, under `claude-<uid>`; `TMPDIR` is
  not used for it. On Linux the bwrap `/tmp` is private; on macOS with real paths the launch must
  set `CLAUDE_CODE_TMPDIR` to the launch's own temporary area (the test does), or the CLI fails
  opening `/tmp/claude-<uid>`.
- The CLI reads `/Library/Application Support/ClaudeCode/managed-settings.json`. Where the host
  has that file, the profile refuses the read and the CLI prints a warning on stderr and goes on.
  Whether the product profile keeps it refused (the Linux child does not see the host's managed
  settings either) is for step 5.
- The negative control is a test-only `PATH` here; the launch option of D3 that skips the
  stand-in check comes with the product launch.

**Test.** `crates/providers/tests/claude_agent_sdk_darwin_storage.rs` (`#[ignore]`, because
`sandbox-exec` does not nest):

```
EVORCH_CLAUDE_CODE_DARWIN_CLI=<path to the pinned darwin claude> \
  cargo nextest run -p providers --test claude_agent_sdk_darwin_storage --run-ignored only
```

Without the variable, or with another binary, the tests fail rather than skip. Since step 3 the
`macos-seatbelt` CI job builds `.#claude-agent-sdk-bridge` on aarch64-darwin and runs the gate with
the bundle's CLI and the bundle's own stand-in (`EVORCH_CLAUDE_CODE_DARWIN_STANDIN`); locally,
without that variable, the stand-in is built from its source. The job runs whenever the SDK path's
crates (`providers`, `routing`, `workbench-host`, `config`), the bridge or the flake change, and the
`ci` aggregate requires it.

**CI time (ADR 0053 owner decision 5), measured on the step-3 PR (run 51076330330, all jobs
started together).** `macos-seatbelt` ended 10m15s after the run's first job started; the new
steps took 3m26s of it (Nix 37 s, bundle build 60 s, manifest unit tests with their compile 92 s,
storage gate 17 s). The last Linux job, `tests (runtime 3/5)`, ended at 36m02s. The macOS job stays
well inside the Linux critical path. **Pin bump:** rerun this gate on the new darwin
binary before the pin gets a darwin entry (D1).

# Pin 0.3.355 / 2.1.355 (offline, no real account)

Raises the pin from 0.3.329 / 2.1.329. Decisions cited below are the user's or the lead's
(question IDs in parentheses); sections above keep describing 2.1.329 as observed then.

**Artifacts.** `@anthropic-ai/claude-agent-sdk` 0.3.355
`sha512-17eq37sz6AMnrKjmIcFA840LZX6lUFTYk2NGNtoKPH9zwTeKXs7GkROWNV7lpC8ipIfGERQ/ZhNA8YwKsyfyxQ==`,
`-linux-x64` `sha512-BAY9OFThLVV2U+m1PLFkYsOiifrV83pM5zBfANZ8GPKkTyyKGG0gOb1tJLhJvYdosL0AlkjwQ8zkmdLvk8YAEg==`,
`-darwin-arm64` `sha512-QSh2J//lY2glxWW7OZrlDVuOgD1uoZkofdz8qsmFEMGHgyuJzR/ulPp9qngD43EotkRbdiPqywRLHqZmBvtGjA==`
(each matched against the tarball before use). `sdk.mjs` sha256
`b6e86f9a6a7b1c028616a7de9b4020d8b49d01c21c91a2e8e75fb7049a78741a`; CLI sha256 x86_64-linux
`74c5538dddbdbacc701f55ada9b49f5b28790929678fcefe7e2e0c0331e48eb2`, aarch64-darwin
`6242fc4c883d615fa49ad051efe64b5879bc8d580252cf5e85ebb6860ee64853` (a Mach-O arm64 binary, never run
here). Node is unchanged (24.19.0; `flake.nix`, `flake.lock` and CI are untouched). `VERIFIED` names
x86_64-linux only; darwin stays `candidate` (the macOS job of the PR builds its bundle, runs the
unit tests and the storage gate).

## What could not be done as planned, and what replaced it

- **No static re-read of G1.** The 2.1.355 CLI is bytecode with no readable source, so the
  re-reading of "1C"/G1 (hook paths, side requests, timeouts, env handling) is impossible. The user
  approved a behavioural substitute (question-0150caf5227416e79d2d82774face70b-0): the effort and
  output rows come from probes of the real CLI plus the CLI's embedded documentation; the model
  list is every model ID found as a string in the executable; and the rejection, hook, egress,
  auto-compaction and MCP-order claims are carried by the suites that run the real CLI (below).
  `VERIFIED` was set only after all of them passed. **Unverified residual: a new hook-skipping or
  egress path cannot be excluded by reading.** What was observed instead: the 9 bridge rejection
  suites (held and released batches, a failing batch hook ends the turn with no further request,
  a mixed batch stops the session) pass on the `-mcp-observed` bundle; the sign-in exchange reaches
  only `platform.claude.com` (`POST /v1/oauth/token`) and `api.anthropic.com` (profile, roles);
  the product's context-pressure probe still compacts only when auto-compaction is enabled.
- **Rejection texts** are the same as in 2.1.329 (`test/rejection-fixtures.json` needed no new text).
- **Bookkeeping kinds.** The 2.1.355 transcript copy has two more kinds, `api-request-route` and
  `call-started`; neither has a `message`, both are added to `BOOKKEEPING` with real lines as test
  data (a real 429 copy). For the 5.x models the CLI also records its own `role: "system"` entry
  (environment, model identity, date) as a request blob; only the blob arm accepts that role now
  (lead-approved deviation from K3/S-4: question-c928dfc9519d500e3d72bdda877ca215-0). Every other
  part of the copy check is unchanged.
- **Plan label.** 2.1.352 added the generic label `Claude subscription` for an account whose plan
  is unknown. It is not on the allowlist and stays an unresolved plan (refused), with and without
  surrounding whitespace.

## Sign-in: the second login page shape (question-f1be97248255cada769c9d39432d5a70-0)

`claude auth login --claudeai` of 2.1.329 prints
`https://claude.com/cai/oauth/authorize?code=true&client_id=...&state=...`; 2.1.355 prints
`https://claude.ai/oauth/authorize?<one opaque token>` (no key, redirect or state). The bridge
keeps its first rule unchanged and has a second exact rule: https, host `claude.ai`, no port,
userinfo or fragment, path `/oauth/authorize`, query exactly one token `[A-Za-z0-9_-]{16,128}`.
On that shape the host skips only the optional state pre-check; its code-shape check stays.
Negative controls: other host or path, an extra key, `=`, userinfo, port, fragment, token length,
and either shape on the other's host.

**Residual.** There is no host-side state binding for the new shape, and 2.1.355 was observed
(against the loopback stand-in, which does not enforce PKCE) not to reject a pasted state it
cannot know. What remains is PKCE (`code_verifier`, enforced by the real token endpoint, not
verified here) and the host's account check after the sign-in. The exchange contacts no host
beyond the two above.

## Effort and output limits per model (probe of the real CLI)

*Historical record.* The effort columns below are the measurement that fed the static table the runtime discovery removed (`EFFORT_MODELS`, `SDK_ONLY_EFFORT_ROWS`, the shared `claude::effort_levels`); the probe named here was replaced by the one of the next section, which reads the levels from the session instead. The output-limit column is still checked by `the_pinned_cli_lowers_a_larger_limit_to_the_upper_limit_the_host_assumes`.

`the_pinned_cli_carries_the_offered_efforts_and_lowers_each_limit_as_assumed` (ignored; bwrap and
the pinned bundle) sends one turn for every model ID the CLI names (29 IDs, found in the
executable) plus the host's own rows, at each of the 5 SDK levels with a limit far above every
model's. **Carried** = the request's `output_config.effort` is the asked level and the request's
model is the asked one. Everything offered is carried; a level that is carried but not offered is
listed in `NOT_OFFERED` with the basis it lacks.

| model | levels carried | thinking | `max_tokens` |
|---|---|---|---|
| `claude-opus-5`, `-5-5`, `-5-6`; `claude-sonnet-5`, `-5-5`, `-5-6`; `claude-haiku-5-5`; `claude-fable-5`, `-5-1`, `-5-2`; `claude-mythos-5`, `-5-1`, `-5-2`; `claude-opus-4-7`, `-4-8` | low medium high xhigh max | adaptive | 128000 |
| `claude-opus-4-6`, `claude-sonnet-4-6` | low medium high max (xhigh is sent as high) | adaptive | 128000 |
| `claude-mythos-preview` | low medium high xhigh max | adaptive | 128000 |
| `claude-opus-4-5` | low medium high (xhigh and max are sent as high) | budget | 64000 |
| `claude-opus-4`, `claude-sonnet-4`, `-4-0`, `-4-5`, `claude-haiku-4-5` | none | budget | 32000 / 64000 |
| `claude-3-5-haiku`, `claude-3-5-sonnet`, `claude-3-7-sonnet` | none | none | 8192 / 8192 / 64000 |
| `claude-opus-4-0`, `claude-opus-4-1` | none as asked: **served as another model** (`claude-opus-5-6`) | adaptive | 128000 |

- **Offered by the host (A(m))**: the levels carried as asked for which the model's own basis (the
  shared reasoning profile, or `SDK_ONLY_EFFORT_ROWS`) lists the level. The two 5.6 models were
  unknown to the shared profile; their row lives only in the SDK table, so the API-key wire is
  untouched (`profile.rs` and `anthropic.rs` have no diff; a test fails if a row appears in both
  places). Both offer low, medium, high, xhigh and max; the CLI's default is medium. The settings
  screen reads the same table for subscription profiles.
- **Carried, not offered** (`NOT_OFFERED`): `claude-mythos-preview` `xhigh`
  (`model_lacks_level`: the model's own levels, the shared profile's row, do not include it).
  Models for which the CLI carries no level as asked (the budgeted-thinking models, the 3.x
  models, and `claude-opus-4-0`/`-4-1`, which it serves as another model) have an empty set and
  are not offered, as before. `claude-haiku-4-5` has levels in the shared profile but the CLI
  carries none, so the SDK does not offer it, as before (not a conflict: its set is empty).
- **Old / new (2.1.329 and 2.1.355, same probe, both bundles)**: the wire is identical except
  (1) `claude-opus-4-0` and `claude-opus-4-1` are served as `claude-opus-5-5` by 2.1.329 and as
  `claude-opus-5-6` by 2.1.355 (not offered in either), and (2) the default effort of the two 5.6
  models went from high to medium. No model lost a level or an upper limit, so no setting that
  was accepted before is refused now (stop S-11 did not occur). The other defaults: the 5.5
  models medium, `claude-opus-5` and `claude-sonnet-5` high.
- The upper limit the host assumes equals the observed `max_tokens` for every probed model.
  `claude-3-opus` (CLI 4096, host 128000) is a pre-existing difference, unchanged.

## Reasoning effort reported by the launched session (W0 of the runtime discovery)

The bridge copies the effort data of the CLI's `initialize` model list into `ready.model_efforts`
(`redact.mjs` `modelEfforts`: at most 64 rows, a closed id alphabet, `value` / resolved Claude id /
`supportsEffort` / `supportedEffortLevels` only, never display text). The host judges an explicit
effort once per launch against the report of the session it launched (see
`docs/dev/providers.md`, "Claude Agent SDK reasoning effort"). Measured with the modified bridge on
the pinned bundle (Claude Code 2.1.355) against the loopback mock; no live call was made.

`the_pinned_cli_carries_the_levels_it_reports_and_the_guard_names_the_rest` (ignored; bwrap and the
bundle) launches every model ID the CLI names, the host's own rows and the aliases of the list
(`default`, `sonnet`, `opus`, `haiku`, `best`, `[1m]` spellings), 40 launch models at each of the 5
SDK levels (201 turns), reads `ready().efforts` of each launch and compares it with the request the
CLI sent.

- **P1 (reported means carried): holds for every pair.** Every level a session reports for its model
  reaches `output_config.effort` exactly as asked, so `REPORTED_NOT_CARRIED` (the version-pinned
  guard of pairs the CLI reports but does not carry) is **empty**.
- **P2 (nothing the old table offered is lost): holds.** Every level the old tables offered
  (`EFFORT_MODELS` and `SDK_ONLY_EFFORT_ROWS`, since removed) is reported by the session for that model.
- **P3 (a model outside the old table works): holds.** The aliases `default`, `sonnet`, `opus` and
  `haiku` are reported with all five levels, resolve to `claude-sonnet-5-6`, `claude-sonnet-5-6`,
  `claude-opus-5-6` and `claude-haiku-5-5`, the request's model is the row's resolved id and the
  effort is carried as asked; so are the `[1m]` ids of the 4.6 and 5.5 models. The long-context ids
  are rows of their own in the list.
- **P4 (record).** What a session reports for a launch model, and what the CLI sends for it:

  | launch model | reported levels | the request |
  |---|---|---|
  | `claude-opus-5`, `-5-5`, `-5-6`; `claude-sonnet-5`, `-5-5`, `-5-6`; `claude-haiku-5-5`; `claude-fable-5`, `-5-1`, `-5-2`; `claude-mythos-5`, `-5-1`, `-5-2`; `claude-opus-4-7`, `-4-8`; `claude-mythos-preview`; the aliases above | low medium high xhigh max | as asked |
  | `claude-opus-4-6`, `claude-sonnet-4-6` (and their `[1m]` ids) | low medium high max | as asked; `xhigh` is not reported (the CLI sends it as `high`) |
  | `claude-opus-4-5` | low medium high | as asked; `xhigh`, `max` are not reported (sent as `high`) |
  | `claude-opus-4`, `claude-sonnet-4`, `-4-0`, `-4-5`, `claude-haiku-4-5`, `claude-3-5-haiku`, `-3-5-sonnet`, `-3-7-sonnet` | row without effort fields | no effort on the wire |
  | `claude-opus-4-0`, `claude-opus-4-1`, `best`, `opus[1m]`, `sonnet[1m]` | not listed | served as `claude-opus-5-6` / `claude-sonnet-5-6` |

  The only difference from the old tables: `claude-mythos-preview` reports and carries `xhigh`,
  which the old table refused. The CLI adds the launch model to the list (G8), and the row of a
  model it adds itself (`claude-opus-5-6`, `-sonnet-5-6`, `-haiku-5-5`) carries effort data with no
  resolved id.
- **Resume.** `a_resumed_session_reports_the_effort_data_of_its_model` (ignored): a session resumed
  from its transcript copy reports the same levels as the fresh launch of the same model and the
  request carries the asked effort.

**Rules that follow from the measurement.**

- *Matching.* The session's row for the launch model is looked up by exact `value`, then by exact
  `resolvedModel`; several rows are intersected (a row that says it supports no effort is the empty
  set; `supportsEffort` omitted with a valid `supportedEffortLevels` is that list; `supportsEffort:
  true` without levels is unusable). A model with no row, a row without effort fields or with an
  invalid shape, a bridge that sends no report, and a malformed report are all *no data*: an
  explicit effort is refused (`reasoning effort ... not sent: Claude Code 2.1.355 gave no usable
  effort data`), an unspecified effort is left to the SDK default and logged once per launch.
- *Where it is judged.* Once per launch, at the end of `launch_session` (after the launch is
  recorded and owned, before the session is handed to its run) and for auxiliary sessions after
  `start_admitted`, never against a table, a cached refusal or another run's report. A live session
  or a held release launches nothing and is not judged again; the credential re-check and the
  measurements judge nothing. The synchronous check keeps only the SDK option's syntax
  (`low|medium|high|xhigh|max`), `temperature` and the output limit.
- *What a refusal is.* `ProviderError::CapabilityRefused`: the session was started and nothing was
  written to it. It is not retried, the role chain does not fall back from it, routing sets no
  cooldown, and it is never an unknown outcome. The launch is retired and its records are left as
  they were (no transition is reported or saved).
- *Guard.* `REPORTED_NOT_CARRIED` names a pair the session reports but the CLI does not carry as
  asked; it is empty for 2.1.355. A pair listed there is refused with what the CLI would send.
- *Settings screen.* A Claude subscription profile offers the SDK's five levels narrowed by the
  levels written for the model; the model's own support is judged at launch, so a level may be
  offered and then refused (the refusal names the levels the model takes).

If the pin moves, repeat the probe and update `REPORTED_NOT_CARRIED` in `limits.rs` (a pair that is
reported but not carried must be listed with what the CLI sends instead).

## Cache, models of the suites, the live shape

- **Suites on 5.5.** The SDK suites that run the real CLI use `claude-sonnet-5-5` and
  `claude-opus-5-5` instead of the 4.6 models (the 4.6 rows and their tests stay: they are
  table rows, not CLI runs). What the CLI sends for 5.x differs and the suites state it: its own
  `system` entries in `messages`, a user message of one text as a plain string, the queued input
  as a block after the tool result, no appended newline or token-budget reminder, and no
  "Continue from where you left off." on an interrupted resume. The context-pressure constants
  were measured again (the enabled CLI compacts at 366,184 tokens of the probe, not 365,790).
- **String and text-block forms (S-7, lifted with a narrowed equivalence A′).** In the mock cache
  and in the independent wire check (implemented separately), for `role: system` and `role: user`
  entries of `messages` only, a plain string equals exactly one `{type: text, text}` block with
  byte-identical text (cache-control placement on a message content block aside). Everything else
  is exact: role, position, count and order of messages, `output_config`, other attributes,
  multi-block content, tool results and images. Negative controls fail (text change across forms,
  two blocks against one concatenated string, an extra attribute, a ToolResult body, id or order,
  a dropped, reordered or added message, a role change, a changed system text, a tool-schema value
  named `cache_control`); positive controls pass (system and history-user string/array swaps).
- **Third-turn judging.** With 5.x the CLI re-serializes the message that holds the previous
  request's cache breakpoint, first seen at the third request of a session (at the message that
  held the second request's breakpoint). The prefix bytes change there. The 2.1.329 bundle does
  the same on `claude-sonnet-5-5` (the same three-request probe on both bundles, identical). The
  literal rule "the follow-up's cache read is at least the previous turn's total input minus 32"
  cannot tell, in this fixture, a reuse of the whole history from a hit on the first entry, because
  a second turn that reads only the first entry already reaches `T1 - 32`. The harness therefore
  judges the third turn of each session as well (`judge_later_turn`, pure, from the usage alone):
  it reaches the previous request's line (`T_previous - 32`), it reads more than the first
  request's input, and the shortfall is recorded. The live check passes only if the existing
  second-turn judging and both third-turn criteria hold for both sessions. The existing judging,
  `TOLERANCE` and the fixture text are unchanged; the six requests and 20 minutes are unchanged.
- **Live shape.** `claude-sonnet-5-6`, effort `low`, `max_tokens` 1024 (question-88defa8aebaff208643b538f3e430011-2;
  the earlier 128 stays the record of fixture 1), `sdk-stage2-fixture-2`; `live_rig`, the example
  and the rehearsal share the constants, and the rehearsal checks model, `max_tokens`, effort and
  `thinking` on all six captured requests. The live result is recorded in the PR, not here.
- **Restart from the previous pin.** The test rewrites a binding to 0.3.329 / 2.1.329 and checks
  the version-difference summary boundary (new session, history kept, no re-dispatch). It edits
  the binding; it does not use a real 2.1.329 transcript copy.

## Defaults and what did not change

New Claude profiles default to `claude-sonnet-5-5` (and list `claude-opus-5-5`,
`claude-haiku-4-5`); nothing is migrated (question-88defa8aebaff208643b538f3e430011-0/-1). The
resume-boundary policy, fallback behaviour, plan-label allowlist, the API-key wire, Node, the
flake and CI are unchanged.
