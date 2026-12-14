#!/usr/bin/env python3
"""wheavy.py DATASET PORT: a note appended to task.notes (the folded candidate) on a task that
already holds 0, 50, 200 and 1000 notes of 30 words, 10 appends each, server times in ms."""
import base64, json, sys, time, urllib.request
d, port = sys.argv[1], sys.argv[2]
pw = open(f"{d}/cfg/root.pass").read().strip()
def sql(q):
    r = urllib.request.Request(f"http://127.0.0.1:{port}/sql", data=q.encode(), headers={
        "Authorization": "Basic " + base64.b64encode(f"root:{pw}".encode()).decode(),
        "surreal-ns": "muster", "surreal-db": "main", "Accept": "application/json"})
    t = time.perf_counter(); res = json.load(urllib.request.urlopen(r, timeout=120)); el = (time.perf_counter() - t) * 1e3
    assert all(x["status"] == "OK" for x in res), res
    return el
body = " ".join(["the relay outage in a watchdog radio anchor sync lease claim parser"] * 3)
for k in (0, 50, 200, 1000):
    sql(f"UPDATE task:['lt03', 11] SET notes = array::repeat('{body}', {k}) RETURN NONE;" if k else "UPDATE task:['lt03', 11] SET notes = [] RETURN NONE;")
    ts = sorted(sql(f"UPDATE task:['lt03', 11] SET notes = array::append(notes, 'one more note about the radio {i}') RETURN NONE;") for i in range(10))
    print(f"{d}: {k:5} notes before: append p50 {ts[5]:.1f} max {ts[-1]:.1f} ms")
sql("UPDATE task:['lt03', 11] SET notes = [] RETURN NONE;")
