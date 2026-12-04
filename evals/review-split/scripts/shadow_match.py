#!/usr/bin/env python3
"""shadow 試行の突合集計。

入力 (../data/): production-r1.json, shadow-<pr>.json, matching.json, validity.json
出力: ../data/shadow-summary.json と、標準出力に Markdown の表。

使い方: python3 scripts/shadow_match.py            （evals/review-split/ で実行）
構成の定義（R1 の同じ対象版）:
  M    本番 Reviewer のみ（基準）
  M+A  M に shadow A を足す      M+B  M に shadow B を足す
  M+A+B  M に A と B を足す（測定のみ）
  A+B  M を外して A と B にする（置換）。A 単独 / B 単独も参考に出す
追加 must = その構成が must として挙げ、M が must として挙げなかった同一指摘のクラスタ。
失う must = M が must として挙げたが、その構成（M を含まない）が must として挙げなかったクラスタ。
"""
import json, glob, os, sys, collections

HERE = os.path.dirname(os.path.abspath(__file__))
DATA = os.path.join(HERE, "..", "data")
A_TAGS = {"authz_boundary", "persistence_recovery", "concurrency", "cache_contract", "compat_protocol"}


def load(name):
    with open(os.path.join(DATA, name), encoding="utf-8") as f:
        return json.load(f)


prod = load("production-r1.json")["prs"]
matching = load("matching.json")["clusters"]
validity = load("validity.json")["judgments"]
shadow = {}
for p in sorted(glob.glob(os.path.join(DATA, "shadow-[0-9]*.json"))):
    d = json.load(open(p, encoding="utf-8"))
    shadow[str(d["pr"])] = d

sev = {}
tag = {}
for pr, d in prod.items():
    for f in d["findings"]:
        sev[f["id"]] = f["severity"]
        tag[f["id"]] = f["category"]
for pr, d in shadow.items():
    for f in d["findings"]:
        sev[f["id"]] = f["severity"]
        tag[f["id"]] = f["tag"]


def raised_must(c, who):
    return any(sev[i] == "must" for i in c[who])


def raised_any(c, who):
    return bool(c[who])


for c in matching:
    for who in ("M", "A", "B"):
        for i in c[who]:
            assert i in sev, f"unknown id {i} in {c['id']}"

# 全 must 指摘が必ずどこかのクラスタに入っていることを確認
in_cluster = {i for c in matching for who in ("M", "A", "B") for i in c[who]}
orphans = [i for i, s in sev.items() if s == "must" and i not in in_cluster]
if orphans:
    sys.exit(f"must findings missing from matching.json: {orphans}")

CONFIGS = {
    "M": ("M",),
    "M+A": ("M", "A"),
    "M+B": ("M", "B"),
    "M+A+B": ("M", "A", "B"),
    "A+B": ("A", "B"),
    "A": ("A",),
    "B": ("B",),
}


def in_cfg(c, cfg):
    return any(raised_must(c, w) for w in CONFIGS[cfg])


m_must = [c for c in matching if raised_must(c, "M")]
rows = {}
for cfg in CONFIGS:
    got = [c for c in matching if in_cfg(c, cfg)]
    added = [c for c in got if not raised_must(c, "M")]
    lost = [c for c in m_must if not in_cfg(c, cfg)]
    vc = collections.Counter(validity[c["id"]]["verdict"] for c in added if c["id"] in validity)
    unjudged = [c["id"] for c in added if c["id"] not in validity]
    added_m_optional = [c["id"] for c in added if c["M"]]
    lost_judged = {c["id"]: validity.get(c["id"], {}).get("verdict") for c in lost}
    prs = collections.Counter(c["pr"] for c in added)
    rows[cfg] = {
        "must_clusters": len(got),
        "added": len(added),
        "added_ids": [c["id"] for c in added],
        "added_validity": dict(vc),
        "added_unjudged": unjudged,
        "added_that_M_raised_as_optional": added_m_optional,
        "added_prs": {str(k): v for k, v in sorted(prs.items())},
        "lost": len(lost),
        "lost_ids": [c["id"] for c in lost],
        "lost_validity": lost_judged,
    }

# PR ごとの内訳
per_pr = {}
for pr in sorted(prod, key=int):
    cs = [c for c in matching if str(c["pr"]) == pr]
    m = [c for c in cs if raised_must(c, "M")]
    a = [c for c in cs if raised_must(c, "A")]
    b = [c for c in cs if raised_must(c, "B")]
    both = [c for c in cs if raised_must(c, "A") and raised_must(c, "B")]
    sh = shadow[pr]
    oos_a = len(sh["out_of_scope"]["A"])
    oos_b = len(sh["out_of_scope"]["B"])
    oos_to_m_a = sum(c.get("oos_A", 0) for c in m)
    oos_to_m_b = sum(c.get("oos_B", 0) for c in m)
    per_pr[pr] = {
        "M_must": len(m), "A_must": len(a), "B_must": len(b),
        "A_and_B_both_must": len(both), "A_only": len(a) - len(both), "B_only": len(b) - len(both),
        "A_must_findings": sum(1 for f in sh["findings"] if f["reviewer"] == "A" and f["severity"] == "must"),
        "B_must_findings": sum(1 for f in sh["findings"] if f["reviewer"] == "B" and f["severity"] == "must"),
        "oos_A": oos_a, "oos_B": oos_b,
        "M_must_in_oos_A": oos_to_m_a, "M_must_in_oos_B": oos_to_m_b,
        "M_must_missed_as_must_by_A_and_B": sum(1 for c in m if not (raised_must(c, "A") or raised_must(c, "B"))),
        "verdict": sh["verdict"],
    }

# 観点の越境: A の must に B 側のタグ、B の must に A 側のタグ
cross = {"A_must_with_B_tag": [], "B_must_with_A_tag": []}
for pr, sh in shadow.items():
    for f in sh["findings"]:
        if f["severity"] != "must":
            continue
        if f["reviewer"] == "A" and f["tag"] not in A_TAGS:
            cross["A_must_with_B_tag"].append(f["id"])
        if f["reviewer"] == "B" and f["tag"] in A_TAGS:
            cross["B_must_with_A_tag"].append(f["id"])

# 同じ指摘を A・B 両方が must で挙げたクラスタのうち、タグ群が割れたもの
both_split = []
for c in matching:
    if raised_must(c, "A") and raised_must(c, "B"):
        ta = {tag[i] in A_TAGS for i in c["A"] if sev[i] == "must"}
        tb = {tag[i] in A_TAGS for i in c["B"] if sev[i] == "must"}
        both_split.append({"id": c["id"], "A_tags": sorted({tag[i] for i in c["A"] if sev[i] == "must"}),
                           "B_tags": sorted({tag[i] for i in c["B"] if sev[i] == "must"}),
                           "tag_groups_differ": ta != tb})

tot_must = {
    "M": sum(1 for i, s in sev.items() if i.startswith("M") and s == "must"),
    "A": sum(1 for f in (x for s in shadow.values() for x in s["findings"]) if f["reviewer"] == "A" and f["severity"] == "must"),
    "B": sum(1 for f in (x for s in shadow.values() for x in s["findings"]) if f["reviewer"] == "B" and f["severity"] == "must"),
}
tot_opt = {
    "M": sum(1 for i, s in sev.items() if i.startswith("M") and s == "optional"),
    "A": sum(1 for f in (x for s in shadow.values() for x in s["findings"]) if f["reviewer"] == "A" and f["severity"] == "optional"),
    "B": sum(1 for f in (x for s in shadow.values() for x in s["findings"]) if f["reviewer"] == "B" and f["severity"] == "optional"),
}
oos_tot = {w: sum(len(s["out_of_scope"][w]) for s in shadow.values()) for w in ("A", "B")}

summary = {
    "must_findings": tot_must, "optional_findings": tot_opt, "out_of_scope_entries": oos_tot,
    "configs": rows, "per_pr": per_pr, "cross_tag": cross, "both_must_clusters": both_split,
    "m_must_clusters": len(m_must),
}
with open(os.path.join(DATA, "shadow-summary.json"), "w", encoding="utf-8") as f:
    json.dump(summary, f, ensure_ascii=False, indent=2)
    f.write("\n")

# Markdown
print("| 構成 | must クラスタ | 追加 must | 追加の有効性 | 失う must |")
print("|---|---:|---:|---|---:|")
vn = {"confirmed": "確認", "likely": "らしい", "wrong": "誤り", "unknown": "判断不能"}
for cfg in ("M", "M+A", "M+B", "M+A+B", "A+B", "A", "B"):
    r = rows[cfg]
    vs = " / ".join(f"{vn[k]} {v}" for k, v in sorted(r["added_validity"].items(), key=lambda kv: list(vn).index(kv[0]))) or "-"
    print(f"| {cfg} | {r['must_clusters']} | {r['added']} | {vs} | {r['lost']} |")
print()
print("| PR | M must | A must | B must | A と B の両方 | A だけ | B だけ | 担当外 A / B | M の must が担当外に出た A / B |")
print("|---|---:|---:|---:|---:|---:|---:|---|---|")
for pr, r in per_pr.items():
    print(f"| #{pr} | {r['M_must']} | {r['A_must']} | {r['B_must']} | {r['A_and_B_both_must']} | {r['A_only']} | {r['B_only']} | {r['oos_A']} / {r['oos_B']} | {r['M_must_in_oos_A']} / {r['M_must_in_oos_B']} |")
print()
print("must 指摘数: ", tot_must, " 任意:", tot_opt, " 担当外:", oos_tot)
print("越境タグ:", {k: len(v) for k, v in cross.items()}, cross)
print("両方が must:", len(both_split), " うちタグ群が割れた:", sum(1 for x in both_split if x["tag_groups_differ"]))
