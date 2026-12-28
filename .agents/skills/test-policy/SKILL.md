---
name: test-policy
description: "テスト追加・修正と関連リファクタリング時に適用するプロジェクトポリシー。イベント駆動の完了検知でflakyを防ぎ、変更範囲に隣接する低価値・重複テストの削除・統合・振る舞い検証への置換を推奨する。必要な契約テストは維持する。trigger: テスト作成, テスト追加, test policy, flaky 修正, sleep, timeout, nextest, integration test, テスト整理, リファクタリング"
---

# test-policy — evorch テスト作成ポリシー

このリポジトリでテストを**作成・修正するときは必ず本ポリシーを適用する**。
目的は flaky テストを構造的に生ませず、回帰検知に役立つ保守可能なテストを維持すること。
事後のリトライや timeout 値の調整で誤魔化さない。

## 変更に伴うテストの健全化

- テストを追加・修正するときや関連コードをリファクタリングするときは、変更対象に隣接する既存テストの価値も確認する。
- 実装や説明文のコピー、重複、公開契約に関係しない内部詳細の固定など、回帰検知に寄与せず保守負担を増やすテストは、今回の変更範囲内で削除・統合・振る舞い検証への置換を推奨する。依頼されるまで低価値なテストを温存する必要はない。ただし、無関係な領域まで整理を広げない。
- 削除前に、そのテストが守る契約と代替の検証を確認する。必要な契約の検証が失われる場合は、振る舞いを確認するテストに置き換える。失敗を消すこと自体を目的に削除せず、原因不明の失敗をテストの無価値さと混同しない。
- 判断基準は「文字列比較かどうか」ではなく「利用者や実行系に必要な契約を検証しているか」。プロトコル出力・シリアライズ形式・送信済みプロンプトのキャッシュ保持など、一致自体が契約の場合は一致検証を維持する。
- 例えば、説明文をコピーして `contains` で照合するだけでは、モデルが指示どおり行動することは証明できない。一方、指定したロールの本文が正しく選択・注入されることを確かめるテストには意味がある。正本を再利用し、説明文の言い換えだけで壊れる二重管理を避ける。
- 整理後は関連テストを実行し、削除・置換の理由と、残した検証が守る契約を報告する。

## 評価 fixture・テスト出力の置き場

評価 fixture やテスト出力などの一時成果物は、別 thread からの参照や明示の保存要件がなければ、`mktemp -d "$TMPDIR/fixture.XXXXXXXX"` などでこの thread の `$TMPDIR` 内に作る。作成・後片付けは sandbox 内でその専用パスだけを対象にし、共有する `$TMPDIR` 自体は消さない。

## 実績のある事故例

`runtime::budget_checkpoint::checkpoints_continue_after_escalation_latches`
(251 回の実ツール呼び出しを伴う integration test) が、テスト内の固定
`timeout(10s)` を共有 CI ランナーの負荷変動で超過し、正常な実行が FAIL と
判定された (正常時 2.5s / 負荷時 10.3s)。本ポリシーはこの種の事故を防ぐ。

## 禁止事項

1. **テスト内の `tokio::time::sleep` / `std::thread::sleep` による待機** — 
   「十分待てば状態が揃うはず」は CI 負荷で必ず破綻する。
2. **完了検知を兼ねた固定 timeout** — `timeout(N秒, 完了future)` で
   「N 秒以内に終わらなければ失敗」は実行時間を正しさの条件に組み込む行為。
3. **成否判定への `Instant` / 実時刻の使用** — 実行時間は正しさの条件でない。

## 代わりに使う手段

- **意味のある完了シグナルを await する**: `runtime.wait(run)` のような
  ライフサイクル待機、EventBus の `recv()`、`tokio::sync::oneshot` /
  `Notify` / `Barrier` など、対象が明示的に発行するイベントで待つ。
- **終端イベントでループを抜ける**: 「これ以上来ない」ではなく
  「terminal event (AgentRunPhase::Done | Error 等) を受信した」と判定する。
- **時間自体を検証する必要がある場合は仮想時間**:
  `#[tokio::test(start_paused = true)]` + `tokio::time::advance()` で
  wall-clock に依存しない時間進行を使う。

## ハング検知はランナーの責務

テストがデッドロックした場合の打ち切りはテストコードではなく
nextest の `slow-timeout` / `terminate-after` (`.config/nextest.toml`) が担う。
現行設定: `period = "180s", terminate-after = 1`。
テスト個別に timeout を書いてはいけない — 全体で一元管理されるため、
正当に長時間走るテスト (大量の実呼び出しを伴う integration test) が
ランナー負荷で誤判定されることを防げる。

## 例外的に時間待機を許容するケース

対象が**シグナルを一切発行できない**外部プロセス・ファイル監視などで
イベント駆動が物理的に不可能な場合のみ、ポーリング+余裕十分な期限を
許容する。その場合はテストコメントに「なぜイベント駆動でないか」の
根拠を書くこと。可能なら対象に通知機構を追加する側の変更を優先する。

## 製品コードの時間予算も対象にする

flaky の原因が製品コードの時間予算（期限、固定の待ち時間、ポーリング間隔を成功条件にしているもの）にある場合も、本ポリシーを適用する。期限の延長・短縮やリトライ追加はテストの timeout 調整と同じ扱いとし、根本修正にしない。

- **優先する手段**: 完了は対象が発行するイベント（読み込み完了、終端状態など）で判定する。優先度や競合は、要求自体をイベントとして扱いキャンセルや後回しで解決する。まずその期限が何を守っているかを特定し、時間以外の仕組みで守る。
- **例外（安全弁）**: ハングに備えた上限は許容する。ただし、通常の成功・失敗の判定に使わないこと、負荷がかかっても届かない十分な値にすること、イベント駆動にできない理由をコメントに書くこと。

## flaky や hang の再現

flaky な失敗や hang を再現したいとき、負荷を「かけて試す」前に、次の順番で絞り込む。
後ろの手段ほど共有マシンへの影響が大きい。

1. **テスト側で競合箇所を狙う** — `Barrier` / `Notify` / `oneshot` などで、競合が起きる
   interleaving をテスト内で決定的に作る。再現できれば負荷は要らず、そのまま回帰テストになる。
2. **並列度を下げる** — `cargo nextest run --test-threads 1`、
   `#[tokio::test(flavor = "multi_thread", worker_threads = 1)]` や current_thread
   ランタイムで、スケジューリングの揺れを減らす/変える。
3. **それでも資源不足の状態が必要な場合に限り**、`scripts/reproduce-under-limits.sh` を使う。

```sh
scripts/reproduce-under-limits.sh --cpus 1 --memory 2G --timeout 180s --repeat 20 -- \
    cargo nextest run -p <crate> <filter>
# 競合する負荷も同じ制限内でかけたい場合 (任意)
scripts/reproduce-under-limits.sh --cpus 1 --timeout 180s --stress-cpus 4 -- <command...>
```

- command とその子孫すべてを systemd の user scope (CPUQuota / MemoryMax / TasksMax) に閉じ込め、
  時間上限 (既定 300s) で scope ごと止める。`--repeat N` は何回中何回失敗したかを集計する。
- 制限をかけられないときは、制限なしでは実行せず非 0 (125) で終了する。
- **制限のない場所で負荷を生成しない**。`while :; do :; done` を sandbox 内で多数走らせる、
  `stress-ng` を直接起動する、といった方法は、共有マシンの CPU を長時間使い切る事故
  (実際に 2 回発生、10〜20 分) の原因になる。負荷が要る場合は `--stress-cpus K` を使う。
  これは同じ制限付き scope の中でだけ起動される。
- sandbox の中には `systemd-run` がなく `/sys` も見えないため、このスクリプトは**使えない**
  (125 で終了する)。承認を得て、`sandbox_access=unsandboxed` と justification
  (例: 「flaky テストを CPU/メモリ制限下で再現するため」) を付けて、sandbox の外で実行する。
- cargo のビルドが重い場合は、先にビルドを済ませて(制限なしで)、制限下ではテストの実行だけにする。

## Test-only features and build variants

The CI lint job runs `scripts/check-build-variants.sh`: the features cargo resolves for `storage` and `runtime` must match its table, and no product build may reach one. It is a script and not a dylint lint because the question spans several cargo invocations, the CI test groups and environment variables, while a dylint lint sees one crate's AST and types.

What the checks cannot judge:

- Request a test feature from `[dev-dependencies]`, or forward it from another test feature; never from a normal or build dependency.
- Do not enable a test hook everywhere just to make feature sets equal. "Off" is a tested behaviour too, and a hook such as fault injection changes the code path.
- Equal feature sets do not imply fewer builds: cargo also tells builds apart by the features of their dependencies. Claim a saving only with a before/after measurement of the same commands (`-v` rustc lines or fingerprints).
- A different `RUSTFLAGS` string rebuilds the same source even though `-C metadata` is unchanged. Keep the flags already set, make an append idempotent, and check that the linker exists on each target (`scripts/tests/test_ci_workflow_config.sh` covers the CI values and the dev shell append).

When the feature set check fails:

1. Run the `cargo tree -e features -i <crate> …` line it prints to find who asks for the feature.
2. Remove the request if no test needs it.
3. If a test needs it, keep the contracts with the feature both on and off covered, update that row of the table, and give the reason and the added build in the PR. The `production` row stays `none none`.

## レビュー時のチェックリスト

- [ ] 新しく追加した時間依存（並行・待機・タイミングに依存する）テストは、merge 前に複数回繰り返し実行し、回数と結果を PR に記載したか
- [ ] 変更対象に隣接する低価値・重複テストを確認し、必要に応じて整理したか
- [ ] 削除・置換で必要な契約の検証を失っていないか
- [ ] 一致検証は文言の固定ではなく、必要な契約を守っているか

- [ ] sleep / 固定 timeout / 実時刻がテストコードに含まれていないか
- [ ] 完了検知は対象からの明示的イベントか
- [ ] 「これ以上イベントが来ない」を timeout で判定していないか
- [ ] CI (共有ランナー) で正常系が 10 倍遅くなっても安定して通る設計か
- [ ] 製品コードの時間予算を成功条件・競合解決に使っておらず、期限調整やリトライで誤魔化していないか

## Integration test layout (aggregated crates)

Every file under `tests/` that Cargo discovers becomes its own binary, and each
binary links the crate and its dependencies again. The crates listed in
`scripts/test-layout.txt` therefore list their targets in `Cargo.toml`
(`autotests = false`) and group their tests into suites.

### Adding a test

- Do not add `tests/<x>.rs`. Add `tests/<suite>/<x>.rs` and `mod <x>;` in that
  suite's `main.rs`. Use the shared helpers through `use crate::…;`; `main.rs`
  declares them with `#[path]`.
- Pick the suite of the same area. Suites stay small (about 5,000 lines) so that
  editing one test rebuilds quickly; add a suite instead of growing a large one.
- A suite name must not start with a feature-scope area name (`settings`,
  `diagnostics`, …): the globs of `scripts/feature-scopes.txt` would then give
  that scope the whole suite.
- Run one module with
  `cargo nextest run -p <crate> --test <suite> -E 'test(/^<x>::/)'`
  (add `--run-ignored only` for ignored measurements).

### Standalone targets

A test keeps its own target only for one of these reasons:

| reason | the test |
|---|---|
| `harness-false` | has its own `main` (`harness = false`) |
| `exact-reexec` | starts `current_exe()` again with `--exact <name>` |
| `process-env` / `cwd` | calls `set_var`, `remove_var` or `set_current_dir` |
| `global-tracing` / `panic-hook` | installs a global subscriber or a panic hook |
| `contract-filter` | is selected by `binary(=<name>)` in `scripts/contract-test-filters.sh` |
| `ci-named` | is named by a CI workflow or `.config/nextest.toml` |
| `pinned` | has its path pinned by a script or a data file |
| `features` / `path-bound` / `envbang` | needs other `required-features`, depends on its own path, or uses a compile-time `env!` |
| `process-state` | changes other process-wide state, such as becoming a child subreaper |

To register one, add its `[[test]]` to `Cargo.toml` and one
`<crate> standalone <target> <reason>` line to `scripts/test-layout.txt`. Its
path is `tests/<target>.rs`, `tests/<target>/main.rs` or a file under `src/`. A new
suite needs a `[[test]]` with `path = "tests/<suite>/main.rs"` and a
`<crate> suite <suite>` line.

### Before moving a test into a suite

Tests of one suite share a process under `cargo test` (nextest runs each test in
its own process). Review what the module does to process-wide state: the APIs of
the table above, `static` values, and one-time initialization. A shared
initialization can be correct: `shared-test-support/log_capture.rs` installs one
subscriber with `Once` and `try_init` and picks its own lines by epoch. Run the
suite once with `cargo test -p <crate> --test <suite>`.

No lint enforces this. A call to such an API does not show whether two tests
interfere, and there are correct uses. If the forbidden use can be defined
exactly, prefer a dylint lint over a text check.

### When `scripts/check-test-layout.py` fails

- L1: put `autotests = false` back in `[package]`.
- L2: make `[[test]]` in `Cargo.toml` and `scripts/test-layout.txt` name the same
  targets; a suite is `tests/<name>/main.rs` with the libtest harness.
- L3: move the new file into a suite, or register it as a target with its reason.
- L4: add `mod <x>;` to the suite's `main.rs` for every `.rs` file beside it, and
  remove declarations without a file. Nested modules and `#[path]` helpers are
  not checked; compare the test list (`cargo nextest list`) when you move them.
