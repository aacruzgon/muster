"""Writes the UI's snapshot fixtures: the wireframes' illustrative world, in the API's shapes.

Run from this directory: `python3 -I make_fixtures.py`. It writes three snapshots
(`muster-ui.snapshot/1`), all at 2026-12-08T17:42:08Z:

- needs-you.json: two tasks blocked on a person, seven claims, one quiet and one whose
  lease is ending (wireframe 01);
- all-clear.json: the same day with nothing blocked on a person (02);
- cannot-vouch.json: the all-clear whose last read failed 41 s after the last good one
  (02's inset).

Each also holds the agents list (`GET /v1/agents`): the orchestrator, seen a minute ago,
and the workers, each holding its claim, so no worker is idle.

The data is made up to be realistic for this deployment, as the wireframes' is. Its
answers have the API's shapes (TaskView, TaskDetail, DoctorReport, Prometheus text),
so the screens read them exactly as they read a server's.
"""

import json
import random
from datetime import datetime, timedelta, timezone

NOW = datetime(2026, 12, 8, 17, 42, 8, tzinfo=timezone.utc)


def ts(dt):
    return dt.strftime("%Y-%m-%dT%H:%M:%S.%f000Z")


def ago(**kw):
    return NOW - timedelta(**kw)


def later(**kw):
    return NOW + timedelta(**kw)


def task(tid, title, status, **extra):
    t = {
        "schema": "muster.task/1",
        "id": tid,
        "title": title,
        "body": "",
        "kind": "task",
        "priority": 2,
        "status": status,
        "labels": [],
        "acceptance": [],
        "files": [],
        "claim_epoch": 1 if status in ("in_progress", "blocked") else 0,
        "rev": 3,
        "created_at": ts(ago(days=6)),
        "updated_at": ts(extra.pop("updated", ago(hours=5))),
    }
    t.update(extra)
    return t


def claim(agent, claimed_min, lease_left_min):
    return {
        "agent": agent,
        "epoch": 1,
        "claimed_at": ts(ago(minutes=claimed_min)),
        "lease_until": ts(later(minutes=lease_left_min)),
    }


def note(tid, author, kind, body, minutes):
    return {"task": tid, "author": author, "kind": kind, "body": body, "created_at": ts(ago(minutes=minutes))}


# The claims: (id, title, agent, claimed min ago, lease left min, notes as (min ago, kind, body)).
CLAIMS = [
    ("mus-88", "R4: notifier, inbox and push adapters", "mac:r4-notifier", 161, 11,
     [(52, "progress", "notice table migration 0004 checked on 4.0.1"),
      (24, "progress", "holder notices worked out from the claim"),
      (3, "progress", "batches per recipient; 41/41 notifier tests pass")]),
    ("mus-91", "K12: neutral agent names (launcher, run)", "debian:k12-agents", 48, 13,
     [(31, "progress", "migration 0005 written; rows checked on 4.0.1"),
      (9, "report", "opened PR #72; migration 0003 checked on 4.0.1")]),
    ("mus-96", "audit PR #71 (D7: compression both ways)", "mac:pr71-audit", 22, 9,
     [(14, "finding", "request bodies capped at 4 MiB decompressed"),
      (6, "finding", "zstd window over 8 MiB answered 413")]),
    ("uwb-151", "OTA image signing for anchor firmware", "mac:uwb-fw-ota", 95, 2,
     [(58, "progress", "signing key loaded from the keychain"),
      (2, "progress", "lease_expiring seen; checking the pane")]),
    ("mus-92", "D6: peer-check modes (tailscale, local, token)", "debian:d6-peer-modes", 71, 14,
     [(34, "progress", "local mode's socket dir: mode 700 check written")]),
    ("mus-95", "C4: muster run (claim, renew, exit mapping)", "debian:codex-c4-run", 39, 12,
     [(27, "progress", "claim before the command starts"),
      (12, "report", "exit mapping rows 1-3 done; SIGTERM pass-through next")]),
    ("gfs-208", "walk timing: STEP_DIRECTION off by one tick", "debian:gfs-walk-timing", 57, 10,
     [(40, "progress", "golden test for STEP_DIRECTION diagonal added"),
      (1, "report", "PR #214 ready for audit: CI green at 8e41d07")]),
]

ON_YOU = [
    ("mus-61", "D3: the reaper, cleanup, clock guard, real store", "debian:pr59-audit-2", 26,
     "read_password: strip every trailing newline (D3), or drop one \\n and refuse more (D5)? "
     "The docs don't say; #59 and #61 must agree.", ["mus-59", "mus-63"]),
    ("uwb-142", "Anchor survey for lab B", "debian:uwb-anchor-cal", 64,
     "Need measured heights of anchors 3 and 4; the CAD file and the survey differ by 40 cm.",
     ["uwb-143", "uwb-147"]),
]

# Per project: (key, name, closed, open ready, open waiting, deferred).
PROJECTS = [("mus", "Muster", 74, 4, 52, 2), ("uwb", "UWB positioning", 168, 1, 37, 0), ("gfs", "Greenfield server", 141, 0, 18, 0)]

DOCTOR = [
    "database", "schema", "schema_definitions", "stale_claims", "hourly_export", "restore_test", "p7_copy",
    "drill", "disk_free", "lingering", "clock_feed", "tailscale_keys", "conflict_rate", "secret_scan",
    "read_latency", "read_latency_p99", "write_latency", "write_latency_p99", "notifier_lag", "notifier_lag_p99",
    "notifier_cursor", "unread_inboxes", "reaper", "store_deadline", "memory", "restarts", "push_failures",
    "health_watch",
]

DETAILS = {
    "database": "SurrealDB 4.0.1 answered a read in 3 ms",
    "schema": "schema version 3, expected 3",
    "hourly_export": "newest export 22 min old",
    "restore_test": "restore test passed at 17:20",
    "p7_copy": "last verified copy 15.6 h old",
    "drill": "decrypt drill passed 3 d ago",
    "tailscale_keys": "node keys expire 2027-04-04 (117 d)",
    "conflict_rate": "0.4% of writes over the last hour",
    "store_deadline": "0 in the last hour",
    "health_watch": "mac:human watches health until 19:00",
}


def histogram(name, label, value, buckets_ms, n, center_ms):
    """Cumulative buckets for n observations around center_ms."""
    rnd = random.Random(f"{name}{value}")
    obs = sorted(max(1.0, rnd.gauss(center_ms, center_ms * 0.35)) for _ in range(n))
    lines = []
    for b in buckets_ms:
        lines.append(f'{name}_bucket{{{label}="{value}",le="{b / 1000}"}} {sum(1 for o in obs if o <= b)}')
    lines.append(f'{name}_bucket{{{label}="{value}",le="+Inf"}} {n}')
    lines.append(f'{name}_sum{{{label}="{value}"}} {sum(obs) / 1000:.6f}')
    lines.append(f'{name}_count{{{label}="{value}"}} {n}')
    return lines


def metrics():
    buckets = [5, 10, 20, 30, 40, 50, 60, 75, 100, 125, 150, 200, 250, 500, 1000, 2500, 5000]
    lines = ["# TYPE muster_requests_total counter"]
    for cmd, n in [("ready", 912), ("show", 1408), ("claim", 211), ("close", 186), ("renew", 4120), ("note", 640)]:
        lines.append(f'muster_requests_total{{command="{cmd}",result="ok"}} {n}')
    lines += ["# TYPE muster_lease_renewals_total counter",
              'muster_lease_renewals_total{result="extended"} 4108',
              'muster_lease_renewals_total{result="revived"} 12',
              "# TYPE muster_lease_expiries_total counter",
              "muster_lease_expiries_total 3",
              "# TYPE muster_store_conflicts_total counter",
              'muster_store_conflicts_total{operation="claim"} 4',
              'muster_store_conflicts_total{operation="renew"} 2',
              "# TYPE muster_store_deadline_exceeded_total counter",
              "# TYPE muster_request_duration_seconds histogram"]
    for cmd, n, c in [("ready", 912, 9), ("show", 1408, 7), ("claim", 211, 21), ("close", 186, 24)]:
        lines += histogram("muster_request_duration_seconds", "command", cmd, buckets, n, c)
    lines += [f"muster_reaper_last_success_timestamp_seconds {int(ago(seconds=12).timestamp())}",
              "# TYPE muster_memory_working_set_bytes gauge",
              'muster_memory_working_set_bytes{process="musterd"} 412000000',
              'muster_memory_working_set_bytes{process="surrealdb"} 498000000',
              "# TYPE muster_memory_limit_bytes gauge",
              'muster_memory_limit_bytes{process="musterd"} 1136000000',
              'muster_memory_limit_bytes{process="surrealdb"} 768000000',
              f"muster_backup_last_export_timestamp_seconds {int(ago(minutes=22).timestamp())}",
              f"muster_backup_last_restore_test_timestamp_seconds {int(ago(minutes=22).timestamp())}"]
    return "\n".join(lines) + "\n"


def samples():
    rnd = random.Random(7)
    out = []
    for i in range(60, -1, -1):
        out.append({
            "at": ts(ago(minutes=i)),
            "read_p95_ms": round(12 + rnd.gauss(0, 1.5) + (6 if 30 < i < 34 else 0), 2),
            "write_p95_ms": round(31 + rnd.gauss(0, 3), 2),
            "memory": round(0.478 + rnd.gauss(0, 0.004), 4),
        })
    return out


def world(on_you):
    tasks, details, ready = [], [], []
    for key, name, closed, n_ready, waiting, deferred in PROJECTS:
        number = 300 if key == "gfs" else 1
        def nid():
            nonlocal number
            number += 1
            return f"{key}-{number}"
        for i in range(closed):
            done = ago(minutes=20 + i * 37) if i < 11 else ago(days=1 + i % 9)
            tasks.append(task(nid(), f"closed work {i}", "closed", outcome="duplicate" if i == 3 else "done",
                              last_claim={"agent": "mac:w-build", "epoch": 1, "ended": "released"}, updated=done))
        for i in range(n_ready):
            t = task(nid(), f"ready work {i}", "open")
            tasks.append(t)
            ready.append(t["id"])
        for i in range(waiting):
            tasks.append(task(nid(), f"waiting work {i}", "open"))
        for i in range(deferred):
            tasks.append(task(nid(), f"deferred work {i}", "open",
                              defer_until=ts(later(minutes=18 if i == 0 else 30 * 24 * 60))))
    for tid, title, agent, claimed, left, notes in CLAIMS:
        tasks.append(task(tid, title, "in_progress", claim=claim(agent, claimed, left), updated=ago(minutes=1)))
        details.append({"task": tasks[-1], "links": [],
                        "notes": [note(tid, agent, k, b, m) for m, k, b in notes]})
    if on_you:
        for tid, title, agent, since, question, holds in ON_YOU:
            t = task(tid, title, "blocked",
                     blocked={"reason": question, "on": "person", "since": ts(ago(minutes=since))},
                     last_claim={"agent": agent, "epoch": 1, "ended": "released"},
                     updated=ago(minutes=since))
            tasks.append(t)
            for h in holds:
                tasks.append(task(h, f"held by {tid}", "open"))
            details.append({"task": t, "links": [{"kind": "blocks", "from": tid, "to": h} for h in holds],
                            "notes": []})
    checks = []
    for c in DOCTOR:
        level = "warn" if c == "tailscale_keys" and on_you else "ok"
        checks.append({"check": c, "level": level, "detail": DETAILS.get(c, "ok")})
    return {
        "schema": "muster-ui.snapshot/1",
        "taken_at": ts(NOW),
        "answered_at": ts(ago(seconds=2)),
        "status": {"api_version": 1, "schema_version": 3, "server_version": "0.9.0",
                   "surrealdb_version": "4.0.1", "min_cli_version": "0.9.0", "now": ts(ago(seconds=2))},
        "projects": [{"key": k, "name": n, "repos": [], "next_number": 400, "created_at": ts(ago(days=40))}
                     for k, n, *_ in PROJECTS],
        "tasks": tasks,
        "ready": ready,
        "details": details,
        "doctor": {"checks": checks},
        "metrics": metrics(),
        "samples": samples(),
        "you": you(on_you),
        "agents": agents(on_you),
    }


def agent(aid, kind, seen_min, claims=(), launcher=None, model=None, first_days=2):
    machine, name = aid.split(":")
    view = {"agent": aid, "machine": machine, "name": name, "kind": kind,
            "first_seen": ts(ago(days=first_days)), "last_seen": ts(ago(minutes=seen_min)),
            "claims": list(claims)}
    if model:
        view["model"] = model
    if launcher:
        view["launcher"] = launcher
        view["run"] = name
    return view


def agents(on_you):
    """What GET /v1/agents answers, read as mac:muster-ui: the orchestrator (no launcher,
    seen a minute ago: the first responder), the workers rex-agent started, each holding
    its claim, the ones that asked you and released, you, and the view itself. No worker
    is idle, as today, when rex-agent spawns each with a task."""
    out = [agent("mac:alancruz-ad", "claude", 1, model="opus 5.5"),
           agent("mac:human", "human", 180),
           agent("mac:muster-ui", "other", 0)]
    for tid, _title, aid, _claimed, _left, notes in CLAIMS:
        kind = "codex" if "codex" in aid else "claude"
        out.append(agent(aid, kind, min(m for m, _k, _b in notes), claims=[tid],
                         launcher="rex-agent", model="gpt-5.6" if kind == "codex" else "opus 5.5"))
    if on_you:
        for _tid, _title, aid, since, _question, _holds in ON_YOU:
            out.append(agent(aid, "claude", since, launcher="rex-agent", model="opus 5.5"))
    out.sort(key=lambda a: (a["machine"], a["name"]))
    return {"answered": {"agents": out}}


def you(on_you):
    """What GET /v1/push and GET /v1/inbox answer when read as mac:human: a push by
    rex, and the notices after the read position (one per task blocked on a person)."""
    notices = []
    if on_you:
        for n, (tid, _title, _agent, since, _question, _holds) in enumerate(ON_YOU):
            notices.append({"agent": "mac:human", "number": 41 + n, "kind": "blocked", "task": tid,
                            "created_at": ts(ago(minutes=since)),
                            "summary": f"{tid}: blocked on a person"})
    return {
        "agent": "mac:human",
        "at": ts(ago(seconds=2)),
        "push": {"answered": {"target": "rex"}},
        "inbox": {"answered": {"notices": notices, "read": 40, "more": False}},
    }


# The task view's fixture: one claimed task with what agents write in reports, so
# the vivid and quiet styles and wide characters can be checked (muster-52, #190).
TASK_BODY = """## What

Colour the task view: links, the head's field labels, file paths such as
crates/muster-ui/src/theme.rs, and `inline code`, unless **bold**. See
[the issue](https://github.com/example/muster/issues/197) or https://example.com/notes.

- keep `src/canvas.rs` measuring by display width
- the quiet style stays: `--style quiet`

| 名前 | 状態 | note |
|---|---|---|
| 日本語 | 完了 | wide cells line up |
| 🚀 rocket | ok | emoji are two cells |
| café | ok | e\u0301 combines |

```sh
cargo test -p muster-ui
```
"""
TASK_REPORT = """**Done.** Both styles render; the overview is unchanged.

> 中文的说明：宽字符按显示宽度换行，不会被悄悄截断。
"""
TASK_NOTES = [
    "Started on `theme.rs`; the syntax inks pass 4.5:1 on the pane and both panels.",
    "## Progress\n\nWidths now come from graphemes; see `docs/ui/README.md` and PR #199.",
]


def task_view(needs):
    snap = json.loads(json.dumps(needs))
    d = next(d for d in snap["details"] if d["task"]["id"] == "mus-88")
    t = d["task"]
    t["body"] = TASK_BODY
    t["report"] = TASK_REPORT
    t["labels"] = ["lane:ui", "phase:3"]
    t["acceptance"] = ["`cargo test -p muster-ui` passes", "a code span never looks like a **warning**"]
    t["files"] = ["crates/muster-ui/src/theme.rs", "crates/muster-ui/src/markdown.rs", "docs/ui/README.md"]
    d["links"] = [{"kind": "blocks", "from": "mus-88", "to": "mus-91"}]
    for i, n in enumerate(d["notes"][:2]):
        n["body"] = TASK_NOTES[i]
    return snap


def main():
    needs = world(on_you=True)
    clear = world(on_you=False)
    stale = json.loads(json.dumps(clear))
    stale["answered_at"] = ts(ago(seconds=41))
    stale["failure"] = "musterd unreachable: connection refused"
    for name, snap in [("needs-you", needs), ("all-clear", clear), ("cannot-vouch", stale),
                       ("task-view", task_view(needs))]:
        with open(f"{name}.json", "w") as f:
            json.dump(snap, f, separators=(",", ":"))
            f.write("\n")


if __name__ == "__main__":
    main()
