#!/usr/bin/env python3
"""Builds live-cases.json: real tasks from this deployment's own Muster project, read with
GET requests only, on which the task detail (05) once matched audits or pull requests
wrongly (PR #502's audits, muster-258 and muster-264). Each case is read in full; the tasks
they link are in the list, and their audits are read in full for their events (notes
dropped). Every task's brief is cut short: the rules here don't read it.

Usage, from a directory to fill (never against anything but a read):

    muster list --json --limit 500 > tasks.json
    muster agents --json > agents.json
    for i in $(jq -r '.tasks[].id' tasks.json); do
        muster show "$i" --notes --events --json > "shows/$i.json"
    done
    python3 make_live_cases.py <that directory>
"""

import json
import os
import sys

CASES = ["muster-223", "muster-25", "muster-211", "muster-107", "muster-115", "muster-220",
         "muster-48", "muster-71", "muster-72", "muster-168"]
# The first audit task: when audit tasks began.
FIRST_AUDIT = "muster-78"


def main(src):
    tasks = {t["id"]: t for t in json.load(open(os.path.join(src, "tasks.json")))["tasks"]}
    agents = json.load(open(os.path.join(src, "agents.json")))

    def show(i):
        return json.load(open(os.path.join(src, "shows", f"{i}.json")))

    listed, details, holders = set(CASES) | {FIRST_AUDIT}, [], set()
    for case in CASES:
        d = show(case)
        details.append({"task": d["task"], "links": d["links"], "notes": d.get("notes") or [],
                        "events": d.get("events") or []})
        for l in d["links"]:
            listed |= {l["from"], l["to"]}
    for i in sorted(listed - set(CASES)):
        t = tasks[i]
        if "audit" in t["labels"] or t["title"].startswith("Audit PR #"):
            d = show(i)
            details.append({"task": d["task"], "links": d["links"], "events": d.get("events") or []})
    for d in details:
        for e in d.get("events") or []:
            holders.add(e["actor"].get("agent"))
        for n in d.get("notes") or []:
            holders.add(n["author"])
    rows = []
    for i in sorted(listed, key=lambda i: int(i.split("-")[1])):
        t = dict(tasks[i])
        t["body"] = t["body"][:160]
        rows.append(t)
    for d in details:
        d["task"]["body"] = d["task"]["body"][:160]
    kept = [a for a in agents["agents"]
            if a["agent"] in holders or a["name"] in ("human", "orchestrator")]
    latest = max([t["updated_at"] for t in rows])
    snap = {
        "schema": "muster-ui.snapshot/1",
        "taken_at": latest,
        "answered_at": latest,
        "status": None,
        "projects": [],
        "tasks": rows,
        "ready": [],
        "details": [],
        "doctor": None,
        "metrics": None,
        "agents": {"answered": {"agents": kept}},
        "dossiers": {"focus": {"task": CASES[0]}, "at": latest, "details": details},
    }
    with open("live-cases.json", "w") as f:
        json.dump(snap, f, separators=(",", ":"), ensure_ascii=False)
        f.write("\n")


if __name__ == "__main__":
    main(sys.argv[1])
