#!/usr/bin/env python3
"""setcmp.py PORT [WORDS]: every vocabulary word's matched tasks across N4, SurrealDB (union of title, body
and note hits, as today's search) against the tantivy prototype's, as whole id sets; then
random multi-word queries through tantivy's own query path against SurrealDB's intersection."""
import base64, json, random, subprocess, sys, time, urllib.request
port, pw = sys.argv[1], open("n4/cfg/root.pass").read().strip()
def sql(q):
    r = urllib.request.Request(f"http://127.0.0.1:{port}/sql", data=q.encode(), headers={
        "Authorization": "Basic " + base64.b64encode(f"root:{pw}".encode()).decode(),
        "surreal-ns": "muster", "surreal-db": "main", "Accept": "application/json"})
    res = json.load(urllib.request.urlopen(r, timeout=3600))
    assert all(x["status"] == "OK" for x in res), str(res)[:300]
    return res
def sset(w):
    res = sql(f"SELECT VALUE record::id(id) FROM task WHERE title @1@ '{w}'; SELECT VALUE record::id(id) FROM task WHERE body @1@ '{w}'; SELECT VALUE record::id(task) FROM note WHERE body @1@ '{w}';")
    return set(f"{p}/{n}" for r in res for p, n in r["result"])
def tset(q):
    out = subprocess.run(["bench/target/release/s7bench", "ids", "idx-n4", q], capture_output=True, text=True, check=True).stdout
    return set(out.split())
# The 39 words of the load seed's text at N4 (#415's naturalized copies), stopwords aside.
VOCAB = """clock claim peer frame antenna audio shader render backup token notifier codec radio anchor
reaper parser sync restore decoder buffer camera schema ranging import lease socket index export
timeline firmware packet webhook drift relay outage gap probe watchdog links"""
V = (sys.argv[2] if len(sys.argv) > 2 else VOCAB).split()
S = {}
bad = 0
for w in V:
    t0 = time.time(); S[w] = sset(w); el = time.time() - t0
    T = tset(w)
    ok = S[w] == T; bad += not ok
    print(f"word {w:10} surreal {len(S[w]):7} tantivy {len(T):7} {'same' if ok else 'DIFF ' + str(len(S[w] ^ T))} ({el:.1f} s)", flush=True)
rng = random.Random(448)
qs = [" ".join(rng.sample(V, k)) for k in [2] * 30 + [3] * 10 + [4] * 5 + [6] * 3]
qs += ["relay outage", "outage radio", "radio anchor", "lease claim", "watchdog probe", "gap links", "relay watchdog"]
for q in qs:
    ws = q.split(); s = set.intersection(*(S[w] for w in ws)); T = tset(q)
    ok = s == T; bad += not ok
    print(f"query {q:45} surreal {len(s):7} tantivy {len(T):7} {'same' if ok else 'DIFF ' + str(len(s ^ T))}", flush=True)
print("differences:", bad)
