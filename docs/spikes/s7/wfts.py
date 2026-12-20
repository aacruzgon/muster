#!/usr/bin/env python3
"""wfts.py DATASET PORT N SEQ LABEL: N note creates on lt04's tasks (task_seq SEQ, so runs don't
collide), first one request each (each with its commit's fsync, sync=every), then N more in one
transaction (the indexes' work without N fsyncs). Client times in ms."""
import base64, json, sys, time, urllib.request
d, port, n, seq, label = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
pw = open(f"{d}/cfg/root.pass").read().strip()
def sql(q):
    r = urllib.request.Request(f"http://127.0.0.1:{port}/sql", data=q.encode(), headers={
        "Authorization": "Basic " + base64.b64encode(f"root:{pw}".encode()).decode(),
        "surreal-ns": "muster", "surreal-db": "main", "Accept": "application/json"})
    t = time.perf_counter(); res = json.load(urllib.request.urlopen(r, timeout=60)); el = (time.perf_counter() - t) * 1e3
    assert all(x["status"] == "OK" for x in res), res
    return el
body = " ".join(["the relay outage in a watchdog radio anchor sync lease claim parser"] * 4)
mk = lambda i, s: f"CREATE note SET task = task:['lt04', {i + 1}], author = 'pc:s7', kind = 'progress', body = '{body} {i}', created_at = time::now(), task_rev = 1, task_seq = {s} RETURN NONE;"
ts = sorted(sql(mk(i, seq)) for i in range(n))
tx = sql("BEGIN; " + " ".join(mk(i, seq + 1) for i in range(n)) + " COMMIT;")
print(f"{label}: one each: n {n} p50 {ts[n//2]:.1f} p95 {ts[int(n*0.95)]:.1f} max {ts[-1]:.1f} ms; {n} in one transaction: {tx:.0f} ms ({tx/n:.2f} ms each); load {open('/proc/loadavg').read().split()[0]}")
