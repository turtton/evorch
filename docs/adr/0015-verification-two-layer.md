# ADR 0015: 検証運用 — CI mock 契約テスト + 定期実 API 検証の2層

## Status

Accepted（2026-08-29、grill による全体構想レビューから確定）. Layer 2 was revised on 2027-01-02 to match the implementation.

## Context

evorch は provider / cache / compaction / sandbox など外部依存が多いハーネスであり、feature overview に書かれた受け入れ基準を「どう証明するか」の運用設計が必要だった。

## Decision

受け入れ基準の証明は2層で運用する。

### 第1層: 継続的検証（CI、常時）

- **mock provider + 録画応答（recorded response fixture）** で契約テストを実行
- 対象: メッセージ変換、tool 呼び出し回線、event stream 形式、compaction、routing 解決、sandbox policy 適用、ADRs の構造的部分
- 外部 API への実アクセスは CI では行わない（料金・レート制限・障害による不安定化を防ぐ）

### Layer 2: manual live checks (by hand, not scheduled)

- Live checks that call real providers are run by hand, for example before a release. CI never runs them (Layer 1).
- The live suites under `crates/providers/tests/` (for example `account_suite/` and `claude_agent_sdk_real_account.rs`) are marked `#[ignore]`. Run them with `cargo test -- --ignored` when needed. They include the subscription sign-in flows.
- The SDK live check in AGENTS.md ("SDK verification") is run by hand before any default switch.
- Results have no fixed storage location. `operations/verification/` was never created.

## Consequences

- mock provider の fixture 形式は v0.1 実装時に仕様化（recorded response の正規化・機密情報除去）
- The weekly live check planned earlier was not implemented. The weekly cron in `release.yml` runs the release scripts, not provider calls.
