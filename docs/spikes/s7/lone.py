#!/usr/bin/env python3
"""Lone searches through the scratch musterd's /v1/search, one at a time: status, hits and time."""
import http.client, json, sys, time, urllib.parse, argparse
ap = argparse.ArgumentParser()
ap.add_argument("--token", required=True); ap.add_argument("--label", default="")
ap.add_argument("--reps", type=int, default=3); ap.add_argument("--project")
ap.add_argument("--limits", default="20"); ap.add_argument("--port", type=int, default=21972); ap.add_argument("queries", nargs="+")
a = ap.parse_args(); token = open(a.token).read().strip()
def search(q, limit):
    query = {"q": q, "limit": str(limit)}
    if a.project: query["project"] = a.project
    c = http.client.HTTPConnection("127.0.0.1", a.port, timeout=30)
    t = time.perf_counter()
    c.request("GET", "/v1/search?" + urllib.parse.urlencode(query), headers={
        "Authorization": f"Bearer {token}", "Accept": "application/json",
        "Muster-Agent": "pc:s7", "Muster-CLI-Version": "0.1.0"})
    r = c.getresponse(); body = r.read(); el = time.perf_counter() - t; c.close()
    hits = len(json.loads(body)["hits"]) if r.status == 200 else body.decode()[:90]
    return r.status, el, hits
search("radio", 1)  # warm
for q in a.queries:
    for limit in map(int, a.limits.split(",")):
        rs = [search(q, limit) for _ in range(a.reps)]
        times = sorted(el for _, el, _ in rs)
        print(json.dumps({"label": a.label, "scope": a.project or "all", "q": q, "limit": limit,
              "status": [s for s, _, _ in rs], "hits": rs[0][2], "s_min": round(times[0], 3),
              "s_med": round(times[len(times)//2], 3), "s_max": round(times[-1], 3),
              "load": open("/proc/loadavg").read().split()[0]}), flush=True)
