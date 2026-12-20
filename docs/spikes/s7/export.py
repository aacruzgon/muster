#!/usr/bin/env python3
"""export.py DATASET PORT OUT: every task's (project, number, title, body) and every note's
(project, number, body) as JSON lines, read project by project from the scratch SurrealDB."""
import base64, json, sys, urllib.request
d, port, out = sys.argv[1], sys.argv[2], sys.argv[3]
pw = open(f"{d}/cfg/root.pass").read().strip()
def sql(q):
    r = urllib.request.Request(f"http://127.0.0.1:{port}/sql", data=q.encode(), headers={
        "Authorization": "Basic " + base64.b64encode(f"root:{pw}".encode()).decode(),
        "surreal-ns": "muster", "surreal-db": "main", "Accept": "application/json"})
    res = json.load(urllib.request.urlopen(r, timeout=600))
    assert res[-1]["status"] == "OK", res
    return res[-1]["result"]
with open(out, "w") as f:
    for p in sql("SELECT VALUE record::id(id) FROM project"):
        for t in sql(f"SELECT VALUE [record::id(id)[1], title, body] FROM task:['{p}', 0]..['{p}', 4294967296]"):
            f.write(json.dumps({"t": [p, t[0], t[1], t[2]]}) + "\n")
        for n in sql(f"SELECT VALUE [record::id(task)[1], body] FROM note WHERE task > task:['{p}', 0] AND task < task:['{p}', 4294967296]"):
            f.write(json.dumps({"n": [p, n[0], n[1]]}) + "\n")
