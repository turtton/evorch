# エラー処理規約

エラーを上位の型へ変換・分類・出力するときの規約。目的は二つある。

- 原因の調査に必要な実体（`serde_json::Error`、`StorageError`、`io::Error` など）を、
  上位エラーへ変換した後も `Error::source()` でたどれるようにする。
- ログ・診断に出してよい情報は、原因の保持とは別の契約（固定分類）で決める。
  原因チェーンを保持しても、それを自動的に表示・記録してはいけない。

lint はこの文書の ID を参照できるが、lint の完成はコード変更の前提ではない。

## ERR-01 原因の保持

`E: std::error::Error` を上位エラーへ変換するとき、次を禁止する。

- `map_err(|e| X(e.to_string()))`
- `X(format!("…{e}"))`、`X(format!("…{e:?}"))`
- `X { reason: e.to_string() }` のようなフィールド形
- 同じ変換を隠す helper

文脈が不要なら `#[from]` と `?` を使う。操作・対象の区別が必要なら variant または
フィールドと `#[source]` を使う。既存の手書き `Error` 実装では `source()` で実体を返す。
文脈を追加するために原因を加工しない。

## ERR-02 分類

ログ・診断の分類は、エラーを網羅的に `match` する `kind() -> XxxErrorKind` で決める。
文字列が必要な出口では `as_str() -> &'static str` で固定リテラルに写す。既存の固定文字列
API はこの写像としてよい。

- `Display`、`Debug`、メッセージの部分一致、入力から組み立てた文字列を分類に使わない。
- 分類と、再試行・拒否・終了コードなどの制御判断を混同しない。
- `source()` で保持した原因は自動的に表示・記録しない。固定分類だけを出すと決めている
  ログ・診断出口には `kind().as_str()` と許可済みの ID だけを出し、`Display`・`Debug`・
  source chain を出さない。

**復元用 descriptor の例（#1312）**: `serde_json::Error::classify()` が `Data` なら、JSON を
現行の型に当てはめられなかった（例: 必須の `scope` がない）ため「保存形式の不一致」とし、
固定ログ名は `descriptor_format_mismatch` とする。壊れた JSON 構文（`Syntax`）や途中で
切れた JSON（`Eof`）、および `Io` は従来の `corrupt_descriptor_json` に分類する。
人向けの表示には serde の詳細を残すが、保存ログには固定の分類名と許可済み ID だけを出す。

## ERR-03 複製・等値

- `Clone` のために文字列化しない。可能なら具体型を直接持ち、非 `Clone` の原因には `Arc` を使う。
  有限の型なら `Arc` で保持する具体的な原因 enum を優先し、異種の開いた境界に限り
  `Arc<dyn Error + Send + Sync>` と明示的な分類を使う。
- `PartialEq` が必要なら**新しい原因 payload のみ**を、固定分類と意味のある構造化値
  （例：HTTP status）で比較する。エラー全体の比較を kind のみに変えない。アドレスも表示文も
  比較しない。
- `source()` を反復して具体型に downcast できることをテストで確認する。
- `#[error(transparent)]` は内側の `source()` を転送するので、残したい型そのものを
  飛ばしていないか注意する。`Box` で包んだ原因も、`source()` の dyn 型は包み方に依存する。
  期待する型へ downcast できることを確認する。

## ERR-04 許可する例外

次の四種だけを例外とする。

| ID | 対象 |
|---|---|
| `external-text` | 外部応答、あるいは既存 API が元から文字列しか返さない場合。分類は受け取った文面ではなく呼出箇所で決める。 |
| `presentation` | 人向け表示、既存の文字列 DTO 等、型付き処理が終わる最終出口。 |
| `redacted` | 秘密を含み得る値の保持・表示自体を禁じる既存境界。生の原因を付けず、安全な固定 variant を返してよい。 |
| `domain` | 下位エラーのない検証違反・欠落・数値 status は型付きの値として表し、架空の source を作らない。 |

ERR-01 の禁止パターンに一致する式を例外として残すときは、必ず直前に次の marker を置く。
**marker のない一致は違反**とする。

```rust
// error-boundary: <例外ID> — <理由・出口>
```

`String` フィールド一般を許可リストにしない。

## ERR-05 適用単位

新規・変更したエラー変換、分類、出力箇所に適用する。未変更の既存箇所を一斉に改修しない。
次にその境界を変更するときに直す。`error-stack`、`anyhow`、`eyre`、共通エラー基盤は導入しない。

## 実例：snapshot の変換

`SnapshotApiError` から `StorageError` への変換は `impl From<SnapshotApiError> for StorageError`
の一箇所に集約している（`crates/storage/src/thread_index/contracts.rs`）。

- 保存の失敗（`Storage`）はそのまま返し、CAS の競合は `StaleMutation`。
- 内容の拒否だけが `StorageError::SnapshotValidation` になり、`source()` で
  `SnapshotApiError`、さらに `InvalidProvenance` では `ExtractionError` をたどれる。
- `StorageError::SnapshotValidation` に保存の失敗や競合は包めない。型の構築経路がこの変換だけ
  だからである。

`RunStore::open` は `RunStoreOpenError::{Storage, InvalidPersistedRunId}` を返し、
`ParseRunIdError` を `source()` に保つ。
