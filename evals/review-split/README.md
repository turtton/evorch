# review-split: 観点別 Reviewer（最終レビュー）の分析と shadow 試行

最終レビューの Reviewer を観点別に分担させる案の判定指標・費用・shadow 試行の記録。結果と推奨は [`report.md`](report.md)（試行結果は §9）。
実運用の試行記録は [`trial-log.md`](trial-log.md) に追記する（運用規則は `AGENTS.md` の Current role boundary）。preset は変更していない。標本は shadow 試行が 8 PR と小さい。

## 構成

| パス | 内容 |
|---|---|
| `report.md` | 分析レポート。§0〜§8 は試行前の計画（当時のまま）、§7 は回答を反映、§9 が shadow 試行の結果と推奨 |
| `data/production-r1.json` | 本番 R1（M）の指摘（8 PR、must 26・任意 24）。PR ごとの head・Reviewer run・判定の ref |
| `data/shadow-<PR>.json` | shadow A/B の指摘（観点タグ・file:line・重要度・担当外）、run ID、判定 |
| `data/matching.json` | M・A・B の指摘を同一視した 40 クラスタ |
| `data/validity.json` | 追加 must と失う must の有効性の一次判定（確認 / らしい / 誤り / 判断不能）と根拠 |
| `data/shadow-summary.json` | `scripts/shadow_match.py` の出力（構成別の追加・失う must、PR 別の観点分割） |
| `data/pr-cost-baseline.json` | PR ごとの Worker 費用・本番 final review 合計（過去の集計の転記）と、本番 R1 の区切り位置 |
| `data/shadow-cost.json` | `scripts/cost_shadow.py` の出力（run ごとのトークン・費用・時間、(a)(b)(c)、K1、K2） |
| `trial-log.md` | C1 PR の R1 に追加する観点 B Reviewer の費用・must の試行記録 |
| `scripts/shadow_match.py` | 突合の集計（DB 不要） |
| `scripts/cost_shadow.py` | 費用の集計（evorch の DB を読み取り専用で開く） |
| `scripts/recovered/` | 再起動で失われた過去の集計スクリプト（会話記録から復元。後述） |

## 再集計の手順

Python 3（標準ライブラリのみ）。

```sh
cd evals/review-split
python3 scripts/shadow_match.py     # data/shadow-summary.json を再生成し、Markdown の表を標準出力に出す
python3 scripts/cost_shadow.py      # data/shadow-cost.json を再生成（DB が必要）
```

- `shadow_match.py` は `data/` の JSON だけを読む。`matching.json` に入っていない must があれば失敗する（突合の取りこぼし検出）。
- `cost_shadow.py` は `~/.config/evorch/evorch-events.db`（環境変数 `EVORCH_DB` で変更）を `mode=ro` で開き、`usage_requests` の `cost_usd`・トークン・時間を run ごとに合計する。書き込みはしない。evorch のサンドボックス内からは DB が見えないので、読み取りに限って隔離外で実行する。
  - 費用は API 公開単価換算（evorch が記録した `cost_usd`）で、サブスクリプションの実額ではない。
  - 本番 R1 の費用は、Reviewer run が複数ラウンドを担うため、R1 判定を出した request（`data/pr-cost-baseline.json` の `r1_last_request_index`）までの合計。8 PR とも過去の集計（`m_r1_cost_usd_rounded`）と一致することを実行時に確認する。
  - 同じ DB が無い環境では再実行できない。`data/shadow-cost.json` が実測結果の記録。
- 有効性の判定（`data/validity.json`）は人手（worker の一次判定）で、スクリプトでは再現できない。判定を変えたら `shadow_match.py` を再実行して集計を更新する。

## 失われたもの（再起動で消えた）

分析の元データと作業ファイルは `$TMPDIR` に置いていたため、evorch の再起動で失われ、リポジトリにはない。

- `merged-v2-reviews.json`（92 判定）、`merged-v2-findings.json`（401 指摘）、`merged-v2-prs.json`（35 PR）、`cost-runs.json`、`cost-work-v2/`、`report-work/`、`README-v2.md`。`report.md` §1〜§4・付録 A の数字はこれらから出したもので、**この文書の表が残っている記録**。
- shadow 試行の入力（`shadow/` の `requirements.md`、`diff.patch`、`src/` のスナップショット）。大きいのでリポジトリには入れない方針で、必要なら PR の対象版（`data/production-r1.json` の head）から `git archive` で再生成できる。
- 復元できたもの: `scripts/recovered/` の `extract_v2.py`（run の `usage_requests` の抜き出し）、`build_v2_cost.py`（判定ごとの費用の分割）、`agg_v2.py`（特徴別の R1 合格率）。会話記録の tool 呼び出しから転記したもので、入力（`merged-v2-*.json` など）が無く、**単体では再実行できない**。`difflib2.py`・`scripts-v2/` の他のスクリプト・`report-work/an*.py`・`shadow/build_shadow.py` は復元していない。
- 再生成に必要なもの: 対象 PR の Reviewer thread の再収集（指摘の正規化、4 フラグの手判定を含む）と、DB（`mode=ro`）からの費用抽出。
