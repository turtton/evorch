# ADR 0011: リリース形態と Diagnostics Issue 化の運用方針

## Status

Accepted（2026-08-29、grill による全体構想レビューから確定）

## Context

grill backlog の「リリース・更新形態」「Diagnostics の Issue 化先」の2問に対するオペレータの決定。

## Decision

### リリース形態

- **nix flake が前提**（オペレータの開発環境）。flake によるビルド・実行を第一の導入経路とする
- バイナリ配布は **GitHub Releases**（`gh release` 運用）。最初のリリースでは、これ以外の配布チャネルは用意しない
- バージョニングは CalVer `YYYY.M.D`（ゼロ詰めなし）。版は公開日（UTC）に CI が決め、v tag は候補 commit に付ける。公開後の bump PR で workspace の版と CHANGELOG.md を更新する。自動更新機能は持たない。手順と実装状況は [docs/dev/release.md](../dev/release.md)
- 公開する commit は、ホストでビルドして署名付き run tag を付け、24 時間以上使ってから署名付き candidate tag を付けたもの。tag の信頼は GitHub の署名検証と tagger email で判定する
- 将来的な Homebrew / cargo install 等は必要になった時点で追加

### Diagnostics Issue 化

- GitHub Issue 投稿は設定 `[issue_submission].mode` で `disabled` / `confirm` / `auto` を選択でき、既定値は `confirm` とする
- `disabled` は投稿しない。`confirm` は送信前にユーザー確認し、構造化された確定値と自由記述から秘密情報を除いた抜粋を含める。`auto` は利用者が明示的に有効にした場合に限り投稿し、構造化された確定値だけを含める。どのモードでも自由記述そのものは送信しない
- デフォルトの Issue 化先は evorch リポジトリ。ユーザー指定 repo は設定で変更可能（同上、設定確定後に定義）

## Consequences

- 自己改善 loop（self-improvement loop）からの Issue 化にも `[issue_submission].mode` と上記の内容制約を適用する

## 改訂履歴

- 2026-12-03: 「Diagnostics Issue 化」と Consequences を、設定可能な投稿モードと内容制約に更新。利用者の回答（question-a23ddd8bf443f72dbed145ccbede6aa0）による。
- 2026-12-18: semver を CalVer に変更し、候補の選び方を追加（ユーザー決定）
