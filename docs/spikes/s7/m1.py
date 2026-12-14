#!/usr/bin/env python3
"""m1.py DATASET PORT LABEL [--project P] [--cap K] QUERY...: the S7 single-statement candidate on a
folded copy (fold.sh): one SELECT over task, every word in its title, body or notes (an AND of
ORs that SurrealDB answers by intersecting the indexes' bitmaps), scored and ranked in SurrealDB,
LIMIT 20, TIMEOUT 2s. With --cap K, instead the cheap probe: the first K+1 matches, unranked."""
import base64, json, sys, time, urllib.request
STOP = set("a an and are as at be but by for if in into is it no not of on or such that the their then there these they this to was will with".split())
d, port, label = sys.argv[1:4]; args = sys.argv[4:]; proj = None; cap = None
while args and args[0].startswith("--"):
    if args[0] == "--project": proj = args[1]
    if args[0] == "--cap": cap = int(args[1])
    args = args[2:]
pw = open(f"{d}/cfg/root.pass").read().strip()
def sql(q):
    r = urllib.request.Request(f"http://127.0.0.1:{port}/sql", data=q.encode(), headers={
        "Authorization": "Basic " + base64.b64encode(f"root:{pw}".encode()).decode(),
        "surreal-ns": "muster", "surreal-db": "main", "Accept": "application/json"})
    t = time.perf_counter(); res = json.load(urllib.request.urlopen(r, timeout=60)); el = time.perf_counter() - t
    return res[-1], el
for q in args:
    words = list(dict.fromkeys(w for w in q.lower().split() if w not in STOP))
    conds, scores, n = [], [], 1
    for w in words:
        conds.append(f"(title @{n}@ '{w}' OR body @{n+1}@ '{w}' OR notes @{n+2}@ '{w}')")
        scores += [f"search::score({n})", f"search::score({n+1})", f"search::score({n+2})"]; n += 3
    where = " AND ".join(conds) + (f" AND project = project:{proj}" if proj else "")
    if cap:
        stmt = f"SELECT VALUE id FROM task WHERE {where} LIMIT {cap + 1} TIMEOUT 2s;"
    else:
        stmt = f"SELECT record::id(id) AS k, {' + '.join(scores)} AS s FROM task WHERE {where} ORDER BY s DESC LIMIT 20 TIMEOUT 2s;"
    runs = [sql(stmt) for _ in range(3)]
    times = sorted(el for _, el in runs); r0 = runs[0][0]
    out = len(r0["result"]) if r0["status"] == "OK" else str(r0["result"])[:60]
    print(json.dumps({"label": label, "scope": proj or "all", "q": q, "cap": cap, "status": [r["status"] for r, _ in runs],
        "rows": out, "s_min": round(times[0], 3), "s_med": round(times[1], 3), "s_max": round(times[2], 3),
        "top": [r["k"] for r in r0["result"][:3]] if r0["status"] == "OK" and not cap else None,
        "load": open("/proc/loadavg").read().split()[0]}), flush=True)
