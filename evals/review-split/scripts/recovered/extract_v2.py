"""[復元] 92 判定の Reviewer run の usage_requests などを evorch DB（mode=ro）から別 DB に抜き出す。
入力 merged-v2-reviews.json は再起動で失われており、このスクリプトだけでは再実行できない。
復元元: run-01m908ep6w8sw4hvjj5r2ta3q0#27.2（パスは環境変数 REVIEW_DATA に置き換え済み）。"""
import sqlite3, json, collections, subprocess, os, concurrent.futures as cf
D = os.environ["REVIEW_DATA"].rstrip("/") + "/"
EVORCH = os.environ.get("EVORCH_BIN", "evorch")
DB = os.path.expanduser("~/.config/evorch/evorch-events.db")
rv = json.load(open(D + "merged-v2-reviews.json"))
runs = sorted({r["reviewer_run_id"] for r in rv})
threads = sorted({r["thread_id"] for r in rv})
c = sqlite3.connect(f"file:{DB}?mode=ro", uri=True)
c.row_factory = sqlite3.Row
out = sqlite3.connect(D + "cost-work-v2/extract-v2.db")
for t in ("usage_requests", "usage_run_threads", "run_ctx", "agent_runs"):
    out.execute(f"drop table if exists {t}")
out.execute(c.execute("select sql from sqlite_master where name='usage_requests'").fetchone()[0])
out.execute("create table usage_run_threads(run_id,thread_id,project_id)")
out.execute("create table run_ctx(run_id,role,name,parent_run_id,terminal_phase,updated_at_ns,message_count)")
q = ",".join("?" * len(threads))
urt = c.execute(f"select * from usage_run_threads where thread_id in ({q})", threads).fetchall()
out.executemany("insert into usage_run_threads values(?,?,?)", [tuple(r) for r in urt])
allruns = sorted({r["run_id"] for r in urt} | set(runs))
for i in range(0, len(allruns), 500):
    ch = allruns[i:i + 500]
    qq = ",".join("?" * len(ch))
    rows = c.execute(f"select * from usage_requests where run_id in ({qq})", ch).fetchall()
    if rows:
        out.executemany("insert into usage_requests values(" + ",".join("?" * len(rows[0].keys())) + ")", [tuple(r) for r in rows])
    rows = c.execute(f"select run_id,role,name,parent_run_id,terminal_phase,updated_at_ns,message_count from run_contexts where run_id in ({qq})", ch).fetchall()
    out.executemany("insert into run_ctx values(?,?,?,?,?,?,?)", [tuple(r) for r in rows])
out.commit()
cnt = collections.Counter(r["reviewer_run_id"] for r in rv)
multi = [r for r, n in cnt.items() if n > 1]


def f(run):
    o = subprocess.run([EVORCH, "inspect", "--db", DB, "run", run, "--full"], capture_output=True, text=True)
    m = json.loads(o.stdout)["result"]["context"]["messages_json"]
    res = []
    for i, x in enumerate(m):
        txt = "".join(b.get("text", "") for b in x["content"] if b.get("type") == "text")
        res.append({"i": i, "role": x["role"], "len": len(txt), "head": txt[:100]})
    return run, res


res = {}
with cf.ThreadPoolExecutor(4) as ex:
    for run, o in ex.map(f, multi):
        res[run] = o
json.dump(res, open(D + "cost-work-v2/msgs-v2.json", "w"), ensure_ascii=False)
