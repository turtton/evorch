"""[復元] 29 PR（確定 24）の特徴別 R1 合格率と R2+ 到達率（report.md §1.2）。
入力 merged-v2-prs.json（同 json の再生成には各 PR の thread の再収集が必要）は再起動で失われた。
復元元: run-01m907kn8k6pz1zach9wt8pg9v#162.2。difflib2.py（D, 収集ヘルパ）は未復元。"""
import json, collections, sys, os
D = os.environ["REVIEW_DATA"].rstrip("/") + "/"
P = json.load(open(D + "merged-v2-prs.json"))
ev = [p for p in P if p["in_evaluation"]]
cf = [p for p in ev if p["result_confirmed"]]
print("全 PR", len(P), "評価対象(旧運用除外後)", len(ev), "結果確定", len(cf), "未確定", [p["pr"] for p in ev if not p["result_confirmed"]])


def rate(name, grp):
    n = len(grp)
    r2 = sum(1 for p in grp if p["final"]["r2plus_needed"])
    print(f"{name:40s} n={n:2d}  R1合格={n-r2:2d}  R2+必要={r2:2d}")


rate("全(確定)", cf)
for k in ("public_interface", "persistence_format", "authz_trust_boundary", "concurrency_async"):
    rate(k + "=true", [p for p in cf if p["generic_flags"][k]["value"]])
    rate(k + "=false", [p for p in cf if not p["generic_flags"][k]["value"]])
for lo, hi in ((0, 0), (1, 1), (2, 2), (3, 4)):
    rate(f"汎用フラグ数 {lo}-{hi}", [p for p in cf if lo <= p["generic_flag_count"] <= hi])
rate("行数>=1000", [p for p in cf if p["lines"]["total_ex_generated"] >= 1000])
rate("行数<1000", [p for p in cf if p["lines"]["total_ex_generated"] < 1000])
rate("モジュール数>=4", [p for p in cf if p["modules"]["module_count"] >= 4])
rate("モジュール数<4", [p for p in cf if p["modules"]["module_count"] < 4])
rate("plan_review_must_resolved", [p for p in cf if p["plan_review_must_resolved"]])
rate("plan-review なし/must なし", [p for p in cf if not p["plan_review_must_resolved"]])
rate("aux cache", [p for p in cf if p["aux_cache_contract"]["value"]])
print("flag counts", collections.Counter(p["generic_flag_count"] for p in cf))
print("R3+", sum(1 for p in cf if p["final"]["reached_r3plus"]))
