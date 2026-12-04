"""[復元] 92 判定ごとの費用・トークン・時間を出す。複数判定の run は判定メッセージの位置で request を分割する。
入力（merged-v2-*.json、extract_v2.py の出力）は再起動で失われている。復元元: run-01m908ep6w8sw4hvjj5r2ta3q0#38.2。
注: 今回の cost_shadow.py は判定メッセージの位置ではなく pr-cost-baseline.json の r1_last_request_index を使う
（現行の DB では messages_json 列がなく、この分割をそのまま再現できないため）。"""
import sqlite3, json, collections, os
D = os.environ["REVIEW_DATA"].rstrip("/") + "/"
e = sqlite3.connect(D + "cost-work-v2/extract-v2.db")
e.row_factory = sqlite3.Row
rv = json.load(open(D + "merged-v2-reviews.json"))
prs = {p["pr"]: p for p in json.load(open(D + "merged-v2-prs.json"))}
msgs = json.load(open(D + "cost-work-v2/msgs-v2.json"))
ctx = {r["run_id"]: dict(r) for r in e.execute("select * from run_ctx")}
reqs = collections.defaultdict(list)
for r in e.execute("select * from usage_requests order by at_ns"):
    reqs[r["run_id"]].append(dict(r))


def agg(rs):
    ok = [r for r in rs if r["status"] == "ok"]
    inp = sum(r["input_tokens"] for r in rs)
    cr = sum(r["cache_read_tokens"] for r in rs)
    cw = sum(r["cache_write_tokens"] for r in rs)
    wall = None
    if rs:
        wall = (max(r["at_ns"] for r in rs) - min(r["at_ns"] - r["duration_ms"] * 1_000_000 for r in rs)) / 1e9
    return dict(requests=len(rs), failed_requests=len(rs) - len(ok), input_tokens_total=inp, fresh_input_tokens=inp - cr - cw,
                output_tokens=sum(r["output_tokens"] for r in rs), cache_read_tokens=cr, cache_write_tokens=cw,
                cost_usd=round(sum(r["cost_usd"] or 0 for r in rs), 6), wall_clock_s=None if wall is None else round(wall, 1),
                model_time_s=round(sum(r["duration_ms"] for r in rs) / 1000, 1), models=sorted({r["model"] for r in rs}))


by_run = collections.defaultdict(list)
for j in rv:
    by_run[j["reviewer_run_id"]].append(j)
out = []
for run, js in by_run.items():
    rs = reqs[run]
    oks = [i for i, r in enumerate(rs) if r["status"] == "ok"]
    bounds = []
    for j in js:
        if run in msgs:
            idx = int(j["ref"].split("#")[1].split(".")[0]) + 1
            ms = msgs[run]
            assert ms[idx]["role"] == "assistant", (run, j["ref"])
            k = sum(1 for x in ms[:idx] if x["role"] == "assistant")
            bounds.append(oks[k])
        else:
            bounds.append(oks[-1])
    order = sorted(range(len(js)), key=lambda t: bounds[t])
    prev = -1
    for rank, t in enumerate(order):
        j = js[t]
        b = bounds[t]
        bucket = rs[prev + 1:b + 1]
        prev = b
        prm = prs.get(j["pr"]) if j.get("pr") else None
        out.append(dict(reviewer_run_id=run, run_name=ctx[run]["name"], review_kind=j["review_kind"], pr=j.get("pr"),
                        pr_size=prm["lines"]["total_ex_generated"] if prm else None, round=j["round"],
                        judgment_index_in_run=rank + 1, judgments_in_run=len(js), verdict=j["verdict"],
                        must_count=j["must_count"], ref=j["ref"],
                        split_method="message-ref" if run in msgs else "whole-run", **agg(bucket)))
json.dump(out, open(D + "cost-work-v2/judgments-v2.json", "w"), ensure_ascii=False, indent=1)
