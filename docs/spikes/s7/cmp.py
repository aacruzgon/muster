#!/usr/bin/env python3
"""cmp.py DATASET PORT [--project P] QUERY...: musterd's top 20 against the tantivy index's."""
import json, subprocess, sys, urllib.parse, urllib.request
d, port = sys.argv[1], sys.argv[2]; args = sys.argv[3:]; proj = None
if args[0] == "--project": proj = args[1]; args = args[2:]
tok = open(f"{d}/pc.token").read().strip()
for q in args:
    qs = {"q": q, "limit": "20"}
    if proj: qs["project"] = proj
    r = urllib.request.Request(f"http://127.0.0.1:{port}/v1/search?" + urllib.parse.urlencode(qs),
        headers={"Authorization": f"Bearer {tok}", "Muster-Agent": "pc:s7", "Muster-CLI-Version": "0.1.0"})
    try:
        m = [h["task"]["id"].replace("-", "/") for h in json.load(urllib.request.urlopen(r, timeout=30))["hits"]]
    except Exception as e:
        m = None
    cmd = [f"{sys.path[0]}/bench/target/release/s7bench", "query", f"idx-{d}", "--reps", "1"] + (["--project", proj] if proj else []) + [q]
    t = json.loads(subprocess.run(cmd, capture_output=True, text=True).stdout.splitlines()[-1])["top"]
    if m is None: print(f"{proj or 'all':5} {q:20} musterd: no answer; tantivy top3 {t[:3]}"); continue
    print(f"{proj or 'all':5} {q:20} same set {len(set(m) & set(t))}/20, same order {sum(a == b for a, b in zip(m, t))}/20, first 5 equal: {m[:5] == t[:5]}")
