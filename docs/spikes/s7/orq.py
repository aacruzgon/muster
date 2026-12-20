#!/usr/bin/env python3
"""orq.py DATASET PORT K QUERY...: SurrealDB 4.0.1's top-k pushdown on an OR of every word in every
field (title, body, notes), K rows by summed score; the rows whose per-word scores are all above
0 are the tasks with every word, ranked by the same sum. Prints time, how many of the K have every
word, and the first 20 of those as ids."""
import base64, json, sys, time, urllib.request
STOP = set("a an and are as at be but by for if in into is it no not of on or such that the their then there these they this to was will with".split())
d, port, k = sys.argv[1], sys.argv[2], int(sys.argv[3])
pw = open(f"{d}/cfg/root.pass").read().strip()
def sql(q):
    r = urllib.request.Request(f"http://127.0.0.1:{port}/sql", data=q.encode(), headers={
        "Authorization": "Basic " + base64.b64encode(f"root:{pw}".encode()).decode(),
        "surreal-ns": "muster", "surreal-db": "main", "Accept": "application/json"})
    t = time.perf_counter(); res = json.load(urllib.request.urlopen(r, timeout=60)); el = time.perf_counter() - t
    return res[-1], el
for q in sys.argv[4:]:
    words = list(dict.fromkeys(w for w in q.lower().split() if w not in STOP))
    conds, per, n = [], [], 1
    for w in words:
        conds += [f"title @{n}@ '{w}'", f"body @{n+1}@ '{w}'", f"notes @{n+2}@ '{w}'"]
        per.append(f"search::score({n}) + search::score({n+1}) + search::score({n+2})"); n += 3
    stmt = (f"SELECT record::id(id) AS k, {' + '.join(per)} AS s, [{', '.join(per)}] AS w FROM task "
            f"WHERE {' OR '.join(conds)} ORDER BY s DESC LIMIT {k} TIMEOUT 2s;")
    r, el = sql(stmt)
    if r["status"] != "OK": print(q, "ERR", str(r["result"])[:80], round(el, 3)); continue
    every = [x["k"] for x in r["result"] if all(v > 0 for v in x["w"])]
    print(json.dumps({"q": q, "k": k, "s": round(el, 3), "rows": len(r["result"]), "with_every_word": len(every),
                      "top20": [f"{p}/{num}" for p, num in every[:20]]}))
