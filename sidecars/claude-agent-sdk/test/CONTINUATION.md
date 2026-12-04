# G0: 継続方式の offline 比較

**結論:** 確定した SDK 副本が残る場合の catalog 変更には、**resume 時だけ**
`systemPrompt: {type: "custom", prompt, snapshot: false}` を指定する R を推奨する。
初回の option を変えなくても、今回の既定方式で作成した副本で成立した。
一方、**同じ方式で副本欠落や sealed pending は解けない**。B は通常の
assistant 終端で offline の 5 本を満たしたが、ToolResult 終端では満たさない。
**B は比較実験であり、ToolResult 終端で不成立のため製品では採用しない。**
従って G0 全体として進行可ではない。本体の拒否条件は維持する。

## 条件と判定

pin は SDK **0.3.329** / CLI **2.1.329** / Node **24.19.0**（Linux x86_64）。
SHA-256 実測:

| 実体 | SHA-256 |
|---|---|
| SDK `sdk.mjs` | `faae08e9641391470f66a4ffe2f9e3a9a1516e30d96ecd2c7365f33ecade9933` |
| CLI | `30e2724e2aecb1bf5dc9f3130901afb71c5fa229051c190a6d7ad9aff6378d6d` |
| Node | `a4c7d261ae62215e73edd637711f09a545535226ae9932c3148342f0b027d56b` |

製品の `BridgeSession`／process guard／bwrap／relay を使用した。実行時の資格情報は
dummy のみ。ネットワークの接続先は loopback TLS mock。テスト入口は SDK の
`query` の option、試験用 user 画像、MCP と SDK 入力の観測だけを差し込み、
製品 bridge、SDK、CLI を置き換えない。B は新しい空の private config にのみ
ファイルを作る。旧副本はバイト比較する。R 同 ID は保存済み JSONL の
バイト列を変えずにコピーし、作業用コピーでも既存バイトが同じ位置に
残ることを確認した。fork は元 ID の作業用コピーも全バイト不変だった。

標本は user の text–PNG–text、別ターンの assistant 本文、同名・同引数の
二 call（`toolu_g0_first` / `toolu_g0_second`）、最初の error result、
第二の result に別の PNG と `artifact://g0/unique-image` を持つ。二枚の PNG は
それぞれ赤・青の 1×1 RGB で、固定 Node で全 chunk の CRC と IDAT の展開結果を
確認した。mock は
過去完了ターンと tool batch 直前の assistant の両方に `thinking` と
`redacted_thinking` を出す。R はそのまま保持する。B の期待値は host の
`Message` から作り、表示用の `Reasoning` を署名付き block に変換しない。
tool の名前・順序・description・schema は `ToolSpec` から別々に検査する。
今回の catalog 差は、同名 tool の description と schema の変更。
単に名前の差だけを見ても旧定義が送られたことを検出できない。

事前の合格線: ① 準備で Messages/callback/dispatch 0、新しい一歩で 1 Messages
かつ 1 新規 `Completed`、② host の role/block 列・call/result 対応の一致、
③ 実 MCP と wire の ordered catalog を別々に照合、④ 署名・opaque の捏造なし、
⑤ B→N の wire prefix と入力由来 cache、および元の副本不変。cache は mock 内の
入力バイト数であり、実サービスのトークン数ではない（許容差 `32 × 4 = 128 bytes`）。

| 候補・標本 | catalog MCP / wire | 判定 | キャッシュ B→N（再利用 / B） |
|---|---|---|---:|
| 陽性対照: 既定 resume・同 catalog、assistant 終端＋二箇所の thinking | 同 / 同 | 成立 | 5695 / 5695 |
| 陰性対照: 既定 resume・変更 catalog、同標本 | 新 / **旧** | 不成立（③） | 5695 / 5695 |
| R: 開始と resume の双方で `snapshot:false`、変更 catalog、同標本 | 新 / 新 | 成立 | 5723 / 5723 |
| R: 既定開始、resume のみ `snapshot:false`、変更 catalog、同標本 | 新 / 新 | **成立** | 5723 / 5723 |
| R: 既定開始、`forkSession` の新 ID を既定 resume、変更 catalog、同標本 | 新 / **旧** | 不成立（③） | 5695 / 5695 |
| R: 副本欠落・実際の sealed pending（host にだけ確定した ToolResult） | — | 未測定（R の適用外） | — |
| A: assistant 終端・ToolResult 終端とも | — | 不成立（公開入力の契約。wire 未測定） | — |
| B: assistant 終端、過去 thinking と tool batch の thinking を持つ由来 | 新 / 新 | 実験上は成立（B は製品不採用） | 4832 / 4832 |
| B: ToolResult 終端、直前の `tool_use` assistant に thinking、user 発言なし | 新 / 新 | **不成立（②）**。⑤の N は未測定 | — |
| B の独立照合の負例: assistant 終端、seed 側だけで画像直後の本文を除去 | 新 / 新 | **不成立（②）**。⑤の N は未測定 | — |

全実測行で、準備時の Messages は **0**、B の Messages は **1**、継続時の
過去 ID の MCP callback と bridge の `ToolCall` は **0** だった。
B-result-end と seed 側の本文欠落の負例を除き、N の Messages は **1**。
生成元標本の二つの call はテストで一度ずつ
実際に答えた（継続時の件数とは別）。SDK の framing を除いて、R の wire には
両方の thinking 組が元の bytes で残った。B の wire にはどちらもない。
MIME・base64 の中身・result ID・artifact ref は一致を検査する。B の期待
role/block 列は固定標本から独立に定義しており、seed 変換後の値を期待値にしない。
seed 側だけで画像直後の本文を 1 個落とすと、実 wire との照合で欠落を検出した。
製品 runtime の実イベントバスを通すテストではなく、`ToolStarted` は未測定。

### 宣言と観測を混同しない

- **R:** `sdk.d.ts:2571–2597,4941` は system prompt の記録 option。
  tools への効果は宣言ではなく上表の実測。`forkSession` は `:896–933`。
  新 UUID に複製できても、旧 catalog を使ったままでは継続成功にならない。
  初回だけ `snapshot:false` にして resume を既定に戻す組合せは未測定。
- **A:** `query` の `prompt` は `string | AsyncIterable<SDKUserMessage>`
  (`:3611–3615`)。`SDKUserMessage` の外側のタグは `'user'`、内側は
  `MessageParam` で「role は user」と用途が明記される (`:6972–6977`)。
  内側を TypeScript が必ず literal `'user'` に絞る、という主張ではない。
  `shouldQuery:false` (`:7019–7021`) は user を次の user と結合できるだけで、
  assistant 入力契約ではない。`getSessionMessages` (`:977`) は読取り、
  `importSessionToStore` (`:1077–1089`) は既存 CLI 副本のコピーであり、
  確定した `Message[]` を新規 session に import する API ではない。
- **B:** `projects/-work/<UUID>.jsonl` と、行の `type`・`uuid`・`parentUuid`・
  `sessionId`・`cwd`・`isSidechain`・`timestamp`・`version`・`userType`・
  `entrypoint`・`message` を前提にする。assistant は `apiBlockIndex` と、
  同じ `message.id` の 1 block / 行。結果は `sourceToolAssistantUUID` で
  元の call 行を指す。これらは同版 CLI の出力で形を確認した字段であり、
  最小必須セットであるとは確認していない。旧 catalog、権限、request 行、
  添付の保存パス、未確定行は転写しない。`sessionStore.load` は使わず、
  `@alpha` 依存なし。公開の `sessionStore` を使っても、host が内部形式の
  `SessionStoreEntry` を生成するなら B (`:7288–7336,7380–7411`)。
  CLI の版や hash が違えば試験の B は停止する。別 pin で改めて実験する場合にも
  更新ごとに project path、UUID 連鎖、block の分割・結合、result の紐付け、
  resume の終端処理を実 wire で見直す必要がある。

ToolResult 終端の B は、seed 側に結果を一度だけ入れ、許可したステップでも
SDK に追加の結果や user 本文を渡さず、空の user content で駆動を試みた。
しかし wire に、履歴の最終 `tool_result` の**後**へ
`assistant: "No response requested."` と `user: []` が入った。この後の要求で
相殺することはせず、そこで停止した。これらを SDK の leading reminder と
みなして隠すと②を偽って通す。**この試行の不成立**であって、未知の SDK
入口まで全否定する結果ではない。実サービスが thinking のない tool 履歴を
受理するかも未確認。B を採用せず、別 pin/別方式の offline 計画判断に戻す。

### 副本欠落・版差への影響

副本欠落や SDK・CLI・Node の版差で R を使えず、A も成立せず B も採用しない
場合、この PR で確認できた継続方式はない。既存の拒否を維持し、lane の方針は
ユーザーに確認中。別 pin・別接続方式の offline 再評価に加え、host が要約した
うえで新しい session を通常の user 入力から始める案も検討中。この案は
旧 session の履歴をそのまま継続するものではなく、未承認・未実装。

### 代表試行の session ID

| 行 | 旧 → 新 |
|---|---|
| 陽性 / 陰性 / resume 時のみ | `d549ff86-6fd1-43c1-a872-c6cac7d89458` → 同 ID |
| 開始時から | `b207127d-c560-4454-a627-f0581ec98cbf` → 同 ID |
| forkSession | `d549ff86-6fd1-43c1-a872-c6cac7d89458` → `c3903ed9-d616-464c-be75-c6a14e36771c` |
| B assistant 終端 | `eb2b3352-e89d-423b-8d88-1313b3e27bc3` → `bde7ca6f-88da-47fb-9218-a70e6904c788` |
| B ToolResult 終端 | `eb2b3352-e89d-423b-8d88-1313b3e27bc3` → `d6384fee-2dbd-4700-aafd-b2086ede8d97` |
| B 本文欠落の負例 | `eb2b3352-e89d-423b-8d88-1313b3e27bc3` → `13aa4054-e9c9-40d8-91aa-a78109a2646e` |

## 再現

Nix の build だけをホストで行い、実行は loopback mock を使うテストに限る。
既存 bridge 試験と同様、G0 は bundle と bwrap が必要な明示実行の試験。
候補の不成立は、期待する**負例を検出できた**ときにテストが通る。

```sh
BUNDLE=$(nix build .#claude-agent-sdk-bridge --no-link --print-out-paths)
EVORCH_CLAUDE_AGENT_SDK_BUNDLE="$BUNDLE" \
  .agents/skills/sandbox-build/scripts/with-dev-env.sh cargo nextest run --offline \
    -p providers --test claude_agent_sdk_bridge --run-ignored only --no-capture

SNAPSHOT_OFF=$(nix build --offline --impure --no-link --print-out-paths --expr \
  'import ./sidecars/claude-agent-sdk/test/continuation-cache-bundle.nix {
    flake = builtins.getFlake (toString ./.); system = builtins.currentSystem;
  }')
for CACHE_BUNDLE in "$BUNDLE" "$SNAPSHOT_OFF"; do
  EVORCH_CLAUDE_AGENT_SDK_BUNDLE="$CACHE_BUNDLE" \
    .agents/skills/sandbox-build/scripts/with-dev-env.sh cargo nextest run --offline \
      -p runtime --test claude_agent_sdk_cache || exit
done
```

検証結果: bridge **14/14**、画像差し替え後の G0 再試験 **2/2**、
既存 SDK cache **7/7**（通常と開始 option 変更の各 bundle）、
pin の Node で sidecar unit **15/15**。cache gate、runtime tests、
製品コード、実認証、既定切替には変更なし。
`check-cache-contracts.sh --group support --list --offline --test claude_agent_sdk_bridge`
は対象 binary が cache suite では `skipped`（0 件）であることを確認した。
全 workspace の gate 実行・全 inventory の再計測はしていない。
