#!/usr/bin/env python3
"""shadow 16 run と本番 R1（M）の費用を evorch の DB から集計し、(a)(b)(c)・K1・K2 を出す。

DB は読み取り専用（mode=ro）。既定の場所は ~/.config/evorch/evorch-events.db。環境変数 EVORCH_DB で変更可。
入力 (../data/): production-r1.json, shadow-<pr>.json, shadow-summary.json（shadow_match.py の出力）, pr-cost-baseline.json
出力: ../data/shadow-cost.json と標準出力の Markdown。
費用は evorch が記録した usage_requests.cost_usd（API 公開単価換算）。サブスクリプションの実額ではない。

本番 R1 の費用は、run の先頭から R1 判定を出した request（pr-cost-baseline.json の r1_last_request_index）まで。
1 つの Reviewer run が複数ラウンドを担うため、境界は R1 判定直後の長い待機（Worker 修正待ち）で確認した。
"""
import json, os, glob, sqlite3, statistics, sys, collections

HERE = os.path.dirname(os.path.abspath(__file__))
DATA = os.path.join(HERE, "..", "data")
DB = os.environ.get("EVORCH_DB", os.path.expanduser("~/.config/evorch/evorch-events.db"))


def load(name):
    with open(os.path.join(DATA, name), encoding="utf-8") as f:
        return json.load(f)


prod = load("production-r1.json")["prs"]
base = load("pr-cost-baseline.json")["prs"]
summary = load("shadow-summary.json")
shadow = {}
for p in sorted(glob.glob(os.path.join(DATA, "shadow-[0-9]*.json"))):
    d = json.load(open(p, encoding="utf-8"))
    shadow[str(d["pr"])] = d

con = sqlite3.connect(f"file:{DB}?mode=ro", uri=True)
con.row_factory = sqlite3.Row


def requests_of(run):
    return [dict(r) for r in con.execute("select * from usage_requests where run_id=? order by at_ns", (run,))]


def agg(rs):
    ok = [r for r in rs if r["status"] == "ok"]
    inp = sum(r["input_tokens"] for r in rs)
    cr = sum(r["cache_read_tokens"] for r in rs)
    cw = sum(r["cache_write_tokens"] for r in rs)
    wall = None
    if rs:
        wall = (max(r["at_ns"] for r in rs) - min(r["at_ns"] - r["duration_ms"] * 1_000_000 for r in rs)) / 1e9
    return {
        "requests": len(rs), "failed_requests": len(rs) - len(ok),
        "input_tokens_total": inp, "fresh_input_tokens": inp - cr - cw,
        "output_tokens": sum(r["output_tokens"] for r in rs),
        "cache_read_tokens": cr, "cache_write_tokens": cw,
        "cost_usd": round(sum(r["cost_usd"] or 0 for r in rs), 6),
        "model_time_s": round(sum(r["duration_ms"] for r in rs) / 1000, 1),
        "wall_clock_s": None if wall is None else round(wall, 1),
        "models": sorted({r["model"] for r in rs}),
    }


def production_r1(pr):
    run = prod[pr]["reviewer_run_id"]
    rs = requests_of(run)
    last = base[pr]["r1_last_request_index"]
    return agg(rs[: last + 1])


per_run = {}
for pr in sorted(prod, key=int):
    per_run[pr] = {"M_R1": production_r1(pr)}
    for who in ("A", "B"):
        per_run[pr][who] = agg(requests_of(shadow[pr]["runs"][who]))

# 本番 R1 の費用が過去の集計（cost-work-v2、丸め後）と合うかの確認
check = {}
for pr in per_run:
    exp = base[pr]["m_r1_cost_usd_rounded"]
    got = round(per_run[pr]["M_R1"]["cost_usd"], 2)
    check[pr] = {"expected": exp, "got": got, "match": abs(exp - got) < 0.0051}

rows = {}
for pr in per_run:
    m = per_run[pr]["M_R1"]["cost_usd"]
    a = per_run[pr]["A"]["cost_usd"]
    b = per_run[pr]["B"]["cost_usd"]
    worker = base[pr]["worker_cost_usd"]
    review = base[pr]["final_review_cost_usd"]
    denom = (worker or 0) + review if worker is not None else None
    rows[pr] = {
        "M_R1": m, "A_R1": a, "B_R1": b,
        "a_MA": a, "a_MB": b, "a_MAB": a + b,
        "b_replace": a + b - m,
        "c_shadow_R1_only": a + b,
        "worker": worker, "final_review_total": review, "denominator": denom,
        "K1_MA": None if not denom else a / denom, "K1_MB": None if not denom else b / denom,
        "K1_MAB": None if not denom else (a + b) / denom, "K1_replace": None if not denom else (a + b - m) / denom,
        "c_over_M_final_review": (a + b) / review if review else None,
    }


def stat(key):
    vs = [r[key] for r in rows.values() if r[key] is not None]
    return {"n": len(vs), "median": statistics.median(vs), "max": max(vs), "mean": sum(vs) / len(vs)}


k1 = {k: stat(k) for k in ("K1_MA", "K1_MB", "K1_MAB", "K1_replace")}
sum_cost = {k: sum(r[k] for r in rows.values()) for k in ("M_R1", "A_R1", "B_R1", "a_MAB", "b_replace")}

k2 = {}
cfg = summary["configs"]
for name, key in (("M+A", "a_MA"), ("M+B", "a_MB"), ("M+A+B", "a_MAB"), ("A+B", "b_replace")):
    total = sum(r[key] for r in rows.values())
    v = cfg[name]["added_validity"]
    conf = v.get("confirmed", 0)
    likely = v.get("likely", 0)
    k2[name] = {
        "cost_total_usd": total, "added_confirmed": conf, "added_likely": likely, "added_unknown": v.get("unknown", 0),
        "per_confirmed": None if not conf else total / conf,
        "per_confirmed_or_likely": None if not (conf + likely) else total / (conf + likely),
    }

out = {"db_check": check, "per_run": per_run, "per_pr": rows, "K1": k1, "totals": sum_cost, "K2": k2,
       "shadow_16_runs_total": {k: sum(per_run[pr][w][k] for pr in per_run for w in ("A", "B"))
                                for k in ("cost_usd", "input_tokens_total", "output_tokens", "model_time_s")}}
with open(os.path.join(DATA, "shadow-cost.json"), "w", encoding="utf-8") as f:
    json.dump(out, f, ensure_ascii=False, indent=2)
    f.write("\n")

print("DB 照合（本番 R1 費用が過去の集計と一致）:", all(v["match"] for v in check.values()), {k: (v["expected"], v["got"]) for k, v in check.items()})
print()
print("| PR | M R1 | A | B | (a) M+A | (a) M+B | (a) M+A+B | (b) 置換 | Worker | final review 合計 | K1 M+A | K1 M+B | K1 M+A+B | K1 置換 |")
print("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")


def pc(x):
    return "-" if x is None else f"{x*100:.0f}%"


def usd(x):
    return "-" if x is None else f"${x:.2f}"


for pr, r in rows.items():
    print(f"| #{pr} | {usd(r['M_R1'])} | {usd(r['A_R1'])} | {usd(r['B_R1'])} | {usd(r['a_MA'])} | {usd(r['a_MB'])} | {usd(r['a_MAB'])} | {usd(r['b_replace'])} | {usd(r['worker'])} | {usd(r['final_review_total'])} | {pc(r['K1_MA'])} | {pc(r['K1_MB'])} | {pc(r['K1_MAB'])} | {pc(r['K1_replace'])} |")
print()
for k, v in k1.items():
    print(k, f"n={v['n']} 中央値 {pc(v['median'])} 最大 {pc(v['max'])} 平均 {pc(v['mean'])}")
print("合計:", {k: round(v, 2) for k, v in sum_cost.items()})
print("shadow 16 run 合計:", out["shadow_16_runs_total"])
print("K2:", json.dumps(k2, ensure_ascii=False))
print()
print("| run | requests | input 合計 | fresh input | output | cache read | 費用 | モデル時間 | wall |")
print("|---|---:|---:|---:|---:|---:|---:|---:|---:|")
for pr, d in per_run.items():
    for w in ("M_R1", "A", "B"):
        x = d[w]
        label = f"#{pr} {'M(本番R1)' if w == 'M_R1' else 'shadow ' + w}"
        print(f"| {label} | {x['requests']} | {x['input_tokens_total']:,} | {x['fresh_input_tokens']:,} | {x['output_tokens']:,} | {x['cache_read_tokens']:,} | {usd(x['cost_usd'])} | {x['model_time_s']}s | {x['wall_clock_s']}s |")
