"""Writes the UI's snapshot fixtures: the wireframes' illustrative world, in the API's shapes.

Run from this directory: `python3 -I make_fixtures.py`. It writes the snapshots
(`muster-ui.snapshot/1`), all at 2026-12-08T17:42:08Z:

- needs-you.json: two tasks blocked on a person, seven claims, one quiet and one whose
  lease is ending (wireframe 01);
- all-clear.json: the same day with nothing blocked on a person (02);
- cannot-vouch.json: the all-clear whose last read failed 41 s after the last good one
  (02's inset);
- since-you-left.json: needs-you after 4 h 37 m away, with the notices you haven't read
  and the events of each task changed since your last look (03 and 07);
- graph.json: needs-you with epics, `blocks` edges and the graphs read for them (04);
- procedures.json: the graph's world whose tasks follow procedures: a run at each kind of step,
  questions for you and for the orchestrator, an audit that serves a run, a breach, and mus-91
  and uwb-148 read in full (docs/procedures.md, "The UI");
- agents.json: wireframe 12's world, at 2026-12-14T17:42:08Z: two orchestrators on two
  machines, three projects with workers holding, idle and finished, a paused one, other
  sessions, people, views and an agent tied to no project (the Agents tab);
- roadmap.json: wireframe 13's world, at 2026-12-30T17:42:08Z: five projects, three with a
  roadmap, its tasks, links and runs (the Roadmap tab). The plans aren't in it: the tests
  work them out from it with `muster-core`, as `musterd` does (`tests/worlds/roadmap.rs`).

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
        "lease": "15m",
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
    out = [agent("mac:orch-ad", "claude", 1, model="opus 5.5"),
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
    t["created_by"] = "mac:orch-ad"
    t["report"] = TASK_REPORT
    t["labels"] = ["lane:ui", "phase:3"]
    t["acceptance"] = ["`cargo test -p muster-ui` passes", "a code span never looks like a **warning**"]
    t["files"] = ["crates/muster-ui/src/theme.rs", "crates/muster-ui/src/markdown.rs", "docs/ui/README.md"]
    d["links"] = [{"kind": "blocks", "from": "mus-88", "to": "mus-91"}]
    for i, n in enumerate(d["notes"][:2]):
        n["body"] = TASK_NOTES[i]
    return snap


# Since you left (wireframes 03 and 07): you last read notice #1870 at 13:05:08, 4 h 37 m
# before now. Closed work is claimed by these agents in turn.
LAST_LOOK = ago(hours=4, minutes=37)
CLOSERS = ["mac:k11-contract", "debian:pr66-audit", "debian:k13-problems", "mac:o3-health"]


def since_you_left(needs):
    snap = json.loads(json.dumps(needs))
    tasks = {t["id"]: t for t in snap["tasks"]}
    serial = iter(range(1, 10_000))
    history = {}

    def event(tid, actor, verb, at, before=None, after=None):
        e = {"id": f"e{next(serial):05d}", "task": tid, "actor": actor, "verb": verb, "at": ts(at)}
        if before is not None:
            e["before"] = before
        if after is not None:
            e["after"] = after
        history.setdefault(tid, []).append(e)

    def agent(a):
        return {"agent": a}

    reaper = {"system": "reaper"}
    claimed = {"status": "in_progress"}
    # The closes while you were away, each claimed 40 minutes before by one of CLOSERS.
    closed = [t for t in snap["tasks"] if t["status"] == "closed"
              and LAST_LOOK < datetime.strptime(t["updated_at"][:19], "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc)]
    for i, t in enumerate(sorted(closed, key=lambda t: t["updated_at"])):
        done = datetime.strptime(t["updated_at"][:19], "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc)
        who = CLOSERS[i % len(CLOSERS)]
        event(t["id"], agent(who), "claimed", done - timedelta(minutes=40), {"status": "open"}, claimed)
        event(t["id"], agent(who), "note_added", done - timedelta(minutes=18))
        event(t["id"], agent("mac:orch-ad"), "closed", done, claimed, {"status": "closed"})
        if i % 3 == 0:
            t["report"] = f"Merged as PR #{60 + i}; CI green, audit clean."
    # The claims held now: each claimed, and its notes; mus-88's lease lapsed while the
    # Mac's lid was closed, and its holder revived it.
    for tid, _title, who, since, _left, notes in CLAIMS:
        start = ago(minutes=since)
        if tid == "gfs-208":
            # Claimed first by another agent, whose lease expired: re-run later.
            event(tid, agent("mac:o3-health"), "claimed", LAST_LOOK + timedelta(minutes=20),
                  {"status": "open"}, claimed)
            event(tid, reaper, "expired", LAST_LOOK + timedelta(minutes=75), claimed, {"status": "open"})
        event(tid, agent(who), "claimed", start, {"status": "open"}, claimed)
        if tid == "mus-88":
            event(tid, reaper, "expired", start + timedelta(minutes=39), claimed, {"status": "open"})
            event(tid, agent(who), "revived", start + timedelta(minutes=57), {"status": "open"}, claimed)
        for m, _k, _b in notes:
            event(tid, agent(who), "note_added", ago(minutes=m))
    # The two that now wait on you: claimed, then blocked on a person.
    for tid, _title, who, since, _question, _holds in ON_YOU:
        start = ago(minutes=since + 50) if tid == "mus-61" else ago(minutes=300)
        event(tid, agent(who), "claimed", max(start, ago(minutes=300)), {"status": "open"}, claimed)
        event(tid, agent(who), "note_added", ago(minutes=since + 12))
        event(tid, agent(who), "blocked", ago(minutes=since), claimed,
              {"status": "blocked", "blocked": {"on": "person", "since": ts(ago(minutes=since))}})
    # Three tasks created by agents while you were away.
    for i, tid in enumerate(["mus-120", "mus-121", "uwb-200"]):
        at = LAST_LOOK + timedelta(minutes=57 + i * 3)
        t = tasks[tid]
        t["created_at"] = ts(at)
        t["updated_at"] = ts(at)
        event(tid, agent("mac:orch-ad"), "created", at, None, {"status": "open"})
    for tid in history:
        last = max(e["at"] for e in history[tid])
        if tid in tasks and tasks[tid]["updated_at"] < last:
            tasks[tid]["updated_at"] = last
    snap["history"] = {"answered": {
        "since": ts(LAST_LOOK),
        "tasks": [{"task": tid, "rev": 3 + len(ev), "events": ev}
                  for tid, ev in sorted(history.items(), key=lambda kv: max(e["at"] for e in kv[1]), reverse=True)],
        "not_read": 0,
    }}
    for t in snap["tasks"]:
        if t["id"] in history:
            t["rev"] = 3 + len(history[t["id"]])
    for d in snap["details"]:
        d["task"] = tasks[d["task"]["id"]]

    # Your inbox: the notices after your read position, #1870.
    numbers = iter(range(1871, 100_000, 7))
    notices = []

    def notice(kind, at, summary, task=None, health=None):
        n = {"agent": "mac:human", "number": next(numbers), "kind": kind, "created_at": ts(at), "summary": summary}
        if task:
            n["task"] = task
        if health:
            n["health"] = health
        notices.append(n)

    def check(name, level, was, detail):
        return {"check": name, "level": level, "was": was, "detail": detail}

    notice("expired", LAST_LOOK + timedelta(minutes=75), "gfs-208: the lease expired", "gfs-208")
    notice("health", LAST_LOOK + timedelta(minutes=125), "health notifier_lag: warn (was ok): p95 22 s",
           health=check("notifier_lag", "warn", "ok", "p95 22 s (120 notices)"))
    notice("health", LAST_LOOK + timedelta(minutes=139), "health notifier_lag: ok (was warn): p95 9 s",
           health=check("notifier_lag", "ok", "warn", "p95 9 s (131 notices)"))
    # A flood: an epic closed and twelve tasks became ready within six minutes.
    for i in range(12):
        tid = f"gfs-{301 + i}"
        notice("ready", LAST_LOOK + timedelta(minutes=170, seconds=30 * i), f"{tid}: ready", tid)
    # Chatter: notifier_cursor warn, ok, warn within eight minutes.
    for i, (level, was) in enumerate([("warn", "ok"), ("ok", "warn"), ("warn", "ok")]):
        notice("health", LAST_LOOK + timedelta(minutes=190 + 4 * i), f"health notifier_cursor: {level} (was {was})",
               health=check("notifier_cursor", level, was, "cursor 48 s behind"))
    for tid, _title, _who, since, _question, _holds in reversed(ON_YOU):
        notice("blocked", ago(minutes=since), f"{tid}: blocked on a person", tid)
    notice("health", ago(minutes=11), "health push_failures: fail (was ok)",
           health=check("push_failures", "fail", "ok", "webhook:phone 3 of 4 batches failed"))
    snap["you"]["inbox"] = {"answered": {"notices": notices, "read": 1870, "more": False}}
    snap["you"]["last_read"] = {"agent": "mac:human", "number": 1870, "kind": "closed", "task": "mus-60",
                                "created_at": ts(LAST_LOOK), "summary": "mus-60: closed"}
    snap["metrics"] += "\n".join([
        "# TYPE muster_notices_total counter",
        'muster_notices_total{kind="ready"} 512',
        'muster_notices_total{kind="closed"} 388',
        'muster_notices_total{kind="lease_expiring"} 141',
        'muster_notices_total{kind="note_added"} 203',
        'muster_notices_total{kind="health"} 24',
        "# TYPE muster_inbox_unread gauge",
        'muster_inbox_unread{agent="mac:human"} 21',
        'muster_inbox_unread{agent="mac:uwb-fw-ota"} 2',
        'muster_inbox_unread{agent="debian:codex-c4-run"} 1',
        'muster_inbox_unread{agent="mac:orch-ad"} 0',
        'muster_inbox_unread{agent="mac:r4-notifier"} 0',
    ]) + "\n"
    return snap


# The dependency graph (wireframe 04), on top of needs-you: the frontier's tasks under
# their epics, linked as the wireframe draws them, recently closed blockers beside them,
# and the graph of each open task that waits on no other, and of each epic, as
# `GET /v1/tasks/{id}/graph` answers.
EPICS = [
    ("mus-70", "Phase 3 · notices", ["mus-74", "mus-80", "mus-88", "mus-93", "mus-94", "mus-97", "mus-100",
                                     "mus-101", "mus-102", "mus-103", "mus-104"]),
    ("mus-71", "Outside this setup", ["mus-90", "mus-91", "mus-92", "mus-95", "mus-96", "mus-99"]),
    ("mus-60", "Phase 1 · stragglers", ["mus-59", "mus-61", "mus-63", "mus-1", "mus-2", "mus-3"]),
    ("uwb-140", "Lab B calibration", ["uwb-142", "uwb-143", "uwb-147", "uwb-148", "uwb-150", "uwb-151"]),
    ("gfs-200", "Walk and timing", ["gfs-207", "gfs-208", "gfs-209", "gfs-211"]),
]

BLOCKS = [
    ("mus-74", "mus-88"), ("mus-80", "mus-88"), ("mus-88", "mus-94"), ("mus-88", "mus-97"),
    ("mus-74", "mus-93"), ("mus-94", "mus-100"), ("mus-97", "mus-100"), ("mus-93", "mus-100"),
    ("mus-100", "mus-101"), ("mus-101", "mus-102"), ("mus-102", "mus-103"), ("mus-102", "mus-104"),
    ("mus-90", "mus-96"), ("mus-96", "mus-99"), ("mus-91", "mus-100"),
    ("mus-59", "mus-61"), ("mus-61", "mus-63"),
    ("uwb-142", "uwb-143"), ("uwb-142", "uwb-147"), ("uwb-148", "uwb-147"), ("uwb-143", "uwb-150"),
    ("uwb-147", "uwb-150"),
    ("gfs-207", "gfs-208"), ("gfs-208", "gfs-211"),
]

# (id, title, status): what the graph draws beyond the claims and the two on you; `closed`
# ones changed within the last hours.
GRAPH_TASKS = [
    ("mus-74", "K11: the notices contract", "closed"), ("mus-80", "audit PR #66", "closed"),
    ("mus-90", "K13: problems 413 and 415", "closed"), ("mus-59", "D2: password files", "closed"),
    ("gfs-207", "walk speed table", "closed"),
    ("mus-93", "O3: health timer", "ready"), ("mus-94", "R5: task column, dedupe", "waiting"),
    ("mus-97", "Gate 3 dry run", "deferred"), ("mus-100", "Gate 3", "waiting"),
    ("mus-99", "D7: compression", "waiting"), ("mus-63", "audit PR #61 (D5)", "waiting"),
    ("mus-101", "Phase 4: budgets", "waiting"), ("mus-102", "Phase 4: ask and answer", "waiting"),
    ("mus-103", "Phase 4: close gates", "waiting"), ("mus-104", "Phase 4: triage", "waiting"),
    ("uwb-143", "calibration solve", "waiting"), ("uwb-147", "multipath model", "waiting"),
    ("uwb-148", "anchor 5 mount", "ready"), ("uwb-150", "field test, lab B", "deferred"),
    ("gfs-209", "diagonal steps", "ready"), ("gfs-211", "run animation sync", "waiting"),
]


def closure(links, root, up):
    seen, found, queue = {root}, [], [root]
    while queue:
        at = queue.pop(0)
        for link in links:
            here, there = (link["to"], link["from"]) if up else (link["from"], link["to"])
            if here != at:
                continue
            found.append(link)
            if there not in seen:
                seen.add(there)
                queue.append(there)
    return found


def graph_world(needs):
    snap = json.loads(json.dumps(needs))
    named = {t for _, _, children in EPICS for t in children} | {e for e, _, _ in EPICS}
    kept = {t["id"] for t in snap["tasks"] if t["status"] in ("in_progress", "blocked")}
    # The numbered filler work makes way for the claims, the two on you and the named tasks:
    # each id is one task, as a server's list has it.
    snap["tasks"] = [t for t in snap["tasks"]
                     if t["status"] in ("in_progress", "blocked") or t["id"] not in named | kept]
    snap["ready"] = [r for r in snap["ready"] if r not in named and r not in kept]
    for n, (tid, title, status) in enumerate(GRAPH_TASKS):
        if status == "closed":
            t = task(tid, title, "closed", outcome="done", updated=ago(minutes=40 + 25 * n))
        elif status == "deferred":
            until = later(minutes=18) if tid == "mus-97" else later(days=2)
            t = task(tid, title, "open", defer_until=ts(until))
        else:
            t = task(tid, title, "open")
        snap["tasks"].append(t)
        if status == "ready":
            snap["ready"].append(tid)
    links = [{"kind": "blocks", "from": a, "to": b} for a, b in BLOCKS]
    for epic, title, children in EPICS:
        snap["tasks"].append(task(epic, title, "open", kind="epic"))
        links += [{"kind": "parent_of", "from": epic, "to": c} for c in children]
    revs = {t["id"]: t["rev"] for t in snap["tasks"]}
    status = {t["id"]: t for t in snap["tasks"]}
    ready = set(snap["ready"])
    # The numbered open work waits for something too, as a server's does: its parent, the
    # first numbered deferred task, is put off.
    parent = next(t["id"] for t in snap["tasks"] if "defer_until" in t and t["id"] not in named)
    waits = {b for a, b in BLOCKS if status[a]["status"] != "closed"}
    for t in snap["tasks"]:
        if (t["status"] == "open" and t["kind"] != "epic" and "defer_until" not in t
                and t["id"] not in ready | waits):
            links.append({"kind": "parent_of", "from": parent, "to": t["id"]})
    roots = [t["id"] for t in snap["tasks"]
             if t["status"] in ("in_progress", "blocked") or t["id"] in ready
             or (t["status"] == "open" and t.get("defer_until", "") > ts(NOW)) or t["kind"] == "epic"]
    reads = []
    for root in roots:
        found = closure(links, root, True) + closure(links, root, False)
        unique = sorted({(l["kind"], l["from"], l["to"]) for l in found})
        ids = {root} | {i for _, a, b in unique for i in (a, b)}
        reads.append({"root": root, "revs": {i: revs[i] for i in sorted(ids) if i in status},
                      "links": [{"kind": k, "from": a, "to": b} for k, a, b in unique]})
    for d in snap["details"]:
        d["links"] = [l for l in links if d["task"]["id"] in (l["from"], l["to"])]
    snap["graph"] = {"answered": {"at": ts(ago(seconds=2)), "roots": reads, "not_read": 0}}
    return snap


# Procedures (docs/procedures.md, "The UI"), on top of the graph: this repository's `pr` in mus
# and uwb, and a shorter `release` in gfs, with a run at each kind of step.
HEADS = {n: (n * 40)[:40] for n in ("3f2a1c9", "9b04e77", "c51d2e0", "77aa0b3", "e80f6d1")}


def step(name, kind, **more):
    return {"name": name, "kind": kind, "evidence": {}, "breach": False, **more}


PR_STEPS = [
    step("build", "work", evidence={"pr": "int", "head": "sha", "branch": "text"}, next="ci"),
    step("ci", "check", by="not_author", evidence={"head": "sha"}, next="audit", on_fail="build"),
    step("audit", "task", evidence={"head": "sha"}, next="decisions", on_fail="build",
         task={"title": "Audit PR #{pr}: {title}", "labels": ["audit"], "body": "Audit it.", "exclude": "authors"}),
    step("decisions", "decision", next="merge", on_fail="build"),
    step("merge", "record", by="not_author", evidence={"merge": "sha", "head": "sha"}, breach=True, next="issue"),
    step("issue", "record", by="not_author", evidence={"issue_closed": "int"}),
]
RELEASE_STEPS = [
    step("build", "work", evidence={"tag": "text"}, next="smoke"),
    step("smoke", "check", by="anyone", next="ship", on_fail="build"),
    step("ship", "record", by="person"),
]


def procedure(project, name, version, steps):
    definition = {"name": name, "description": "", "start": {"evidence": {}}, "step": steps}
    if name == "pr":
        definition.update(head="head", on_new_head="ci")
    return {"project": project, "name": name, "version": version, "definition": definition,
            "defined_by": "mac:orch-ad", "defined_at": ts(ago(days=9))}


def run(at, rounds, since, evidence=(), head=None, name="pr", version=3, **more):
    """A run at step `at`; `evidence` is (step, by, minutes ago, fields) of each pass that stands."""
    out = {"name": name, "version": version, "step": at, "since": ts(ago(minutes=since)),
           "round": rounds[at], "rounds": rounds, "heads": [], "start": {},
           "evidence": {st: {"fields": fields, "by": by, "at": ts(ago(minutes=m)), "round": rounds.get(st, 1)}
                        for st, by, m, fields in evidence},
           "authors": [], "breaches": 0}
    if head:
        out.update(head=HEADS[head], heads=[HEADS[head]])
    out.update(more)
    return out


def question(n, by, to, minutes, text, options=(), answer=None):
    out = {"n": n, "question": text, "options": list(options), "to": to, "by": by, "at": ts(ago(minutes=minutes))}
    if answer:
        who, when, words = answer
        out.update(answer=words, answered_by=who, answered_at=ts(ago(minutes=when)))
    return out


def procedures_world(graph):
    snap = json.loads(json.dumps(graph))
    tasks = {t["id"]: t for t in snap["tasks"]}
    orch, k12, c4 = "mac:orch-ad", "debian:k12-agents", "debian:codex-c4-run"
    snap["procedures"] = [procedure("mus", "pr", 3, PR_STEPS), procedure("uwb", "pr", 1, PR_STEPS),
                          procedure("gfs", "release", 1, RELEASE_STEPS)]

    def passed(pr, head, who, minutes, *more):
        """The passes of build, ci and the rest, 12 minutes apart from `minutes` ago."""
        sha = HEADS[head]
        out = [("build", who, minutes, {"pr": pr, "head": sha, "branch": f"agent/{who.split(':')[1]}"})]
        for i, (st, by, fields) in enumerate(more):
            out.append((st, by, minutes - 12 * (i + 1), fields or {"head": sha}))
        return out

    # Sent back by CI, its worker on it again; it asks the orchestrator something.
    tasks["mus-88"]["procedure"] = run("build", {"build": 2, "ci": 1}, 31, head="77aa0b3")
    tasks["mus-88"]["decisions"] = [
        question(1, "mac:r4-notifier", orch, 12, "Rebase on the inbox PR first, or after the audit?")]
    # In its second audit, by another agent; the first found something.
    tasks["mus-91"].update(
        procedure=run("audit", {"build": 2, "ci": 2, "audit": 2}, 26,
                      passed(72, "3f2a1c9", k12, 50, ("ci", orch, None)), head="3f2a1c9", awaits="mus-141"),
        decisions=[question(1, k12, "person", 95, "Keep `rex` in the launcher's name?", ["yes", "no"],
                            ("mac:human", 80, "No: any launcher's name is taken."))])
    # Waits for your answers before it merges.
    tasks["mus-95"].update(
        procedure=run("decisions", {"build": 1, "ci": 1, "audit": 1, "decisions": 1}, 17,
                      passed(81, "9b04e77", c4, 55, ("ci", orch, None), ("audit", "mac:pr81-audit", None)),
                      head="9b04e77"),
        decisions=[question(1, c4, orch, 60, "Is SIGHUP in scope?", (), (orch, 58, "Yes.")),
                   question(2, c4, "person", 33, "What does `muster run` exit with when the lease is lost while "
                            "the command goes on?", ["4, and stop it", "the command's own code"]),
                   question(3, "mac:pr81-audit", "person", 20, "Merge before the CLI freeze on Friday?")])
    # Asks you while it works.
    tasks["mus-92"].update(
        procedure=run("build", {"build": 1}, 71),
        decisions=[question(1, "debian:d6-peer-modes", "person", 9,
                            "May the socket's directory be 0750, so that the backup user reads it?")])
    # Its CI was never reported: it has sat there for 5 hours.
    tasks["mus-93"]["procedure"] = run("ci", {"build": 1, "ci": 1}, 312, passed(79, "c51d2e0", "mac:o3-health", 312),
                                       head="c51d2e0")
    snap["ready"].remove("mus-93")
    # Done, and merged out of order.
    everything = [("ci", orch, None), ("audit", "debian:pr66-audit", None), ("decisions", "debian:pr66-audit", {}),
                  ("merge", orch, {"merge": HEADS["e80f6d1"], "head": HEADS["77aa0b3"]}),
                  ("issue", orch, {"issue_closed": 413})]
    rounds = {st["name"]: 1 for st in PR_STEPS}
    tasks["mus-90"]["procedure"] = run("issue", rounds, 100, passed(74, "77aa0b3", "debian:k13-problems", 190, *everything),
                                       head="77aa0b3", ended="done")
    tasks["uwb-148"]["procedure"] = run(
        "audit", {"build": 1, "ci": 1, "audit": 1}, 58,
        passed(31, "c51d2e0", "mac:uwb-mount", 90, ("ci", orch, None))
        + [("merge", orch, 41, {"merge": HEADS["e80f6d1"], "head": HEADS["9b04e77"]})],
        head="c51d2e0", version=1, breaches=1, ended="breached")
    tasks["gfs-208"]["procedure"] = run("build", {"build": 1}, 57, name="release", version=1)
    tasks["gfs-209"]["procedure"] = run("build", {"build": 1}, 600, name="release", version=1)
    # The audits: two of mus-91's run, one of mus-95's.
    auditor = "debian:pr72-audit-2"
    title = "Audit PR #72: K12: neutral agent names"
    serves = lambda t, n: {"task": t, "step": "audit", "round": n}
    snap["tasks"] += [
        task("mus-140", title, "closed", outcome="done", labels=["audit"], serves=serves("mus-91", 1),
             last_claim={"agent": "mac:pr72-audit", "epoch": 1, "ended": "released"}, updated=ago(minutes=64)),
        task("mus-141", f"{title} (round 2)", "in_progress", claim=claim(auditor, 24, 12), labels=["audit"],
             serves=serves("mus-91", 2), updated=ago(minutes=5)),
        task("mus-142", "Audit PR #81: C4: muster run", "closed", outcome="done", labels=["audit"],
             serves=serves("mus-95", 1), updated=ago(minutes=19),
             last_claim={"agent": "mac:pr81-audit", "epoch": 1, "ended": "released"})]
    snap["details"].append({"task": snap["tasks"][-2], "links": [], "notes": [
        note("mus-141", auditor, "progress", "the first round's finding is fixed; reading the migration", 5)]})
    snap["agents"]["answered"]["agents"].append(
        agent(auditor, "codex", 5, claims=["mus-141"], launcher="rex-agent", model="gpt-5.6"))
    snap["agents"]["answered"]["agents"].sort(key=lambda a: (a["machine"], a["name"]))
    snap["graph"]["answered"]["roots"].append({"root": "mus-141", "revs": {"mus-141": 3}, "links": []})
    snap["you"]["inbox"]["answered"]["notices"] += [
        {"agent": "mac:human", "number": 50, "kind": "decision", "task": "mus-95", "created_at": ts(ago(minutes=33)),
         "summary": "mus-95: question 2: What does `muster run` exit with when the lease is lost?"},
        {"agent": "mac:human", "number": 51, "kind": "step", "task": "uwb-148", "created_at": ts(ago(minutes=41)),
         "summary": "uwb-148: pr: breached at audit (head c51d2e0)"}]

    serial = iter(range(70_000, 80_000))
    events = {"mus-91": [], "uwb-148": []}

    def event(tid, who, verb, minutes, before=None, after=None):
        e = {"id": f"e{next(serial):05d}", "task": tid, "actor": {"agent": who}, "verb": verb, "at": ts(ago(minutes=minutes))}
        if before is not None:
            e["before"] = before
        if after is not None:
            e["after"] = after
        events[tid].append(e)

    def moved(tid, who, verb, minutes, before, after, **more):
        event(tid, who, verb, minutes, dict(zip(("step", "round"), before)),
              {"ended": None, **dict(zip(("step", "round"), after)), **more})

    for tid, who in (("mus-91", k12), ("uwb-148", "mac:uwb-mount")):
        start = 190 if tid == "mus-91" else 170
        event(tid, orch, "created", start, None, {"status": "open"})
        event(tid, orch, "procedure_started", start, None, {"name": "pr", "version": 3, "step": "build", "round": 1})
        event(tid, who, "claimed", start - 10, {"status": "open"},
              {"status": "in_progress", "claim": {"agent": who, "epoch": 1}})
    raised = tasks["mus-91"]["decisions"][0]
    asked = {k: v for k, v in raised.items() if not k.startswith("answer")}
    event("mus-91", k12, "decision_raised", 95, None, {"decision": asked, "decisions": [{"n": 1, "answered": False}]})
    event("mus-91", "mac:human", "decision_answered", 80, None,
          {"decision": raised, "decisions": [{"n": 1, "answered": True}]})
    moved("mus-91", k12, "step_passed", 78, ("build", 1), ("ci", 1), head=HEADS["e80f6d1"])
    moved("mus-91", orch, "step_passed", 74, ("ci", 1), ("audit", 1))
    moved("mus-91", "mac:pr72-audit", "step_failed", 66, ("audit", 1), ("build", 2),
          reason="Must-fix: migration 0005 drops the old name. Keep it for one release.")
    moved("mus-91", k12, "step_passed", 50, ("build", 2), ("ci", 2), head=HEADS["3f2a1c9"])
    moved("mus-91", orch, "step_passed", 38, ("ci", 2), ("audit", 2))
    moved("uwb-148", "mac:uwb-mount", "step_passed", 90, ("build", 1), ("ci", 1), head=HEADS["c51d2e0"])
    moved("uwb-148", orch, "step_passed", 78, ("ci", 1), ("audit", 1))
    event("uwb-148", orch, "step_breached", 41, {"ended": None}, {"step": "audit", "round": 1, "ended": "breached"})
    tasks["mus-91"]["procedure"]["since"] = ts(ago(minutes=38))
    full = []
    for tid, held in events.items():
        t = tasks[tid]
        notes = next((d["notes"] for d in snap["details"] if d["task"]["id"] == tid), [])
        full.append({"task": t, "links": [], "notes": notes, "events": held})
    # Each detail holds its task as listed.
    by_id = {t["id"]: t for t in snap["tasks"]}
    for d in snap["details"]:
        d["task"] = by_id[d["task"]["id"]]
    snap["dossiers"] = {"focus": {"task": "mus-91"}, "at": ts(ago(seconds=2)), "details": full}
    return snap


# Task and agent detail (wireframes 05 and 06), on top of since-you-left: mus-74, K11's
# notices contract, closed with evidence at 16:12 after a lapse while the Mac's lid was
# closed, its PR #66 audited as mus-80; and mac:r4-notifier, 2 h 41 m into mus-88, with
# its plan, a question the orchestrator answered, and a record of closes by Claude
# Opus 5.5 workers over the last days (one audit missed, one lease expired, one closed
# before audit tasks began). Every audit task links `relates_to` to the task it audits.
def at_clock(h, m):
    return NOW.replace(hour=h, minute=m, second=0, microsecond=0)


def detail_world(base, focus):
    snap = json.loads(json.dumps(base))
    # The world numbers its open work over the claims' ids (mus-88, mus-91 …): here each
    # id is one task, the claim's, as a server's list has it.
    claimed = {t["id"] for t in snap["tasks"] if t["status"] != "open"}
    snap["tasks"] = [t for t in snap["tasks"] if t["status"] != "open" or t["id"] not in claimed]
    snap["ready"] = [r for r in snap["ready"] if r not in claimed]
    tasks = {t["id"]: t for t in snap["tasks"]}
    serial = iter(range(50_000, 60_000))
    details = {}

    def actor(a):
        return {"system": "reaper"} if a == "reaper" else {"agent": a}

    def event(tid, who, verb, at, before=None, after=None):
        e = {"id": f"e{next(serial):05d}", "task": tid, "actor": actor(who), "verb": verb, "at": ts(at)}
        if before is not None:
            e["before"] = before
        if after is not None:
            e["after"] = after
        details.setdefault(tid, {"notes": [], "events": []})["events"].append(e)

    def held(agent, epoch):
        return {"status": "in_progress", "claim": {"agent": agent, "epoch": epoch}}

    def add_note(tid, author, kind, body, at):
        details.setdefault(tid, {"notes": [], "events": []})["notes"].append(
            {"task": tid, "author": author, "kind": kind, "body": body, "created_at": ts(at)})
        event(tid, author, "note_added", at)

    def close(tid, agent, at, report, outcome="done"):
        t = tasks[tid]
        t.update(status="closed", outcome=outcome, report=report, updated_at=ts(at),
                 last_claim={"agent": agent, "epoch": 1, "ended": "released"})
        t.pop("claim", None)

    # The epic, the audit, and the tasks mus-74 links.
    tasks["mus-70"].update(title="Phase 3", kind="epic", status="open", outcome=None, report=None)
    tasks["mus-70"].pop("outcome"); tasks["mus-70"].pop("report")
    tasks["mus-77"].update(title="ADR 0006: notices and inboxes", status="closed", outcome="done")
    tasks["mus-93"].update(title="O3: health notices to mac:human")
    k11 = tasks["mus-74"]
    k11.update(title="K11: the notices contract", priority=1, labels=["contract", "lane:core", "phase:3"],
               body="The notices contract (docs/notices.md, ADR 0006): in muster-core, NoticeKind with the holder "
                    "kinds, a Subscription keyed by agent, Notice and PushTarget; the inbox Store methods; the /v1 "
                    "operations and views; openapi.yaml regenerated. Label: contract.",
               acceptance=["NoticeKind: holder kinds", "Subscription keyed by agent",
                           "inbox Store methods, MemStore", "listInbox, markInboxRead, push",
                           "openapi.yaml regenerated"],
               created_at=ts(at_clock(11, 2)), created_by="mac:orch-ad", claim_epoch=1)
    close("mus-74", "mac:k11-contract", at_clock(16, 12),
          "K11 done. NoticeKind, Notice, PushTarget in core; Store notice methods declared, MemStore follows "
          "them; 4 /v1 ops with views; openapi.yaml regenerated; muster schema inbox and push. 212 tests pass. "
          "PR #66.")
    audit = tasks["mus-80"]
    audit.update(title="Audit PR #66: K11: the notices contract", labels=["audit"], priority=1,
                 created_at=ts(at_clock(15, 24)))
    close("mus-80", "debian:pr66-audit", at_clock(16, 5), "No must-fix left after the re-audit.")
    k11_links = [{"kind": "parent_of", "from": "mus-70", "to": "mus-74"},
                 {"kind": "relates_to", "from": "mus-80", "to": "mus-74"},
                 {"kind": "blocks", "from": "mus-74", "to": "mus-88"},
                 {"kind": "blocks", "from": "mus-74", "to": "mus-93"},
                 {"kind": "relates_to", "from": "mus-74", "to": "mus-77"}]
    w = "mac:k11-contract"
    event("mus-74", "mac:orch-ad", "created", at_clock(11, 2), None, {"status": "open"})
    event("mus-74", "mac:orch-ad", "linked", at_clock(11, 3))
    event("mus-74", w, "claimed", at_clock(12, 40), {"status": "open"}, held(w, 1))
    add_note("mus-74", w, "progress", "core types done, store next", at_clock(13, 40))
    event("mus-74", "reaper", "expired", at_clock(14, 31), held(w, 1), {"status": "open"})
    event("mus-74", w, "revived", at_clock(14, 48), {"status": "open"}, held(w, 1))
    add_note("mus-74", w, "progress", "revived after the lid; resuming", at_clock(14, 49))
    add_note("mus-74", w, "report", "PR #66 opened: 4 commits on agent/k11", at_clock(15, 20))
    add_note("mus-74", "debian:pr66-audit", "finding", "F1 must-fix: Subscription key. Fixed on the branch.",
             at_clock(15, 41))
    add_note("mus-74", "debian:pr66-audit", "finding", "Re-audit: no must-fix left.", at_clock(15, 58))
    event("mus-74", "mac:orch-ad", "closed", at_clock(16, 12), held(w, 1), {"status": "closed", "outcome": "done"})
    # The audit task: claimed, closed at 16:05, and a note 20 s later moves its last change.
    a80 = "debian:pr66-audit"
    event("mus-80", "mac:orch-ad", "created", at_clock(15, 24), None, {"status": "open"})
    event("mus-80", a80, "claimed", at_clock(15, 26), {"status": "open"}, held(a80, 1))
    event("mus-80", a80, "closed", at_clock(16, 5), held(a80, 1), {"status": "closed", "outcome": "done"})
    add_note("mus-80", a80, "report", "No must-fix left after the re-audit.", at_clock(16, 5) + timedelta(seconds=20))
    tasks["mus-80"]["updated_at"] = ts(at_clock(16, 5) + timedelta(seconds=20))

    # mac:r4-notifier on mus-88: its plan, its notes and a question answered.
    r4 = "mac:r4-notifier"
    tasks["mus-88"]["body"] = ("The notifier: change feed → inbox, once; holder notices; subscriptions; push "
                               "adapters (rex, webhook); the inbox API; lease_expiring scan.")
    start = ago(minutes=161)
    event("mus-88", r4, "claimed", start, {"status": "open"}, held(r4, 1))
    add_note("mus-88", r4, "progress", "Read ADR 0004 and 0006; starting the reader.", start + timedelta(minutes=1))
    add_note("mus-88", r4, "question", "Batch window 5 s per recipient?", at_clock(15, 22))
    add_note("mus-88", "mac:orch-ad", "progress", "Yes: 5 s per recipient.", at_clock(15, 23))
    add_note("mus-88", r4, "progress",
             "Plan:\n\n- [x] feed reader with overlap and delivered set\n- [x] notice write once (notice_once), "
             "batching\n- [x] holder notices from the claim\n- [ ] push adapters: rex, webhook (HMAC)\n"
             "- [ ] inbox API: GET /v1/inbox wait, read\n- [ ] P0.4 load test port", at_clock(17, 39))
    add_note("mus-88", r4, "finding", "Stamps can arrive 0.6 s late (P0.4 agrees).", at_clock(16, 30))
    details["mus-88"]["notes"].sort(key=lambda n: n["created_at"])
    details["mus-88"]["events"].sort(key=lambda e: e["at"])

    # The record: closes by Opus 5.5 workers in the last days, and one from before audit
    # tasks began (the first was created on 2 December).
    record_links = {}
    for i, (tid, who, pr, audited, expired, human) in enumerate([
            ("mus-60", "mac:k12-old", 60, True, False, False),
            ("mus-61x", None, None, False, False, False),
            ("mus-62", "mac:k11-contract", 62, True, True, False),
            ("mus-63", "debian:k13-problems", 63, False, False, True),
            ("mus-64", "mac:k11-contract", 64, True, False, False),
            ("mus-19", "mac:k11-contract", 19, False, False, False)]):
        if who is None:
            continue
        t = tasks[tid]
        claimed = ago(days=10, hours=4) if tid == "mus-19" else ago(days=2 + i, hours=4)
        done = claimed + timedelta(hours=2 + i)
        t.update(title=f"closed work by {who}", created_at=ts(claimed - timedelta(hours=1)))
        close(tid, who, done, f"Merged as PR #{pr}; CI green.")
        event(tid, who, "claimed", claimed, {"status": "open"}, held(who, 1))
        if human:
            add_note(tid, "mac:human", "progress", "Use the second fixture.", claimed + timedelta(minutes=50))
        if expired:
            event(tid, "reaper", "expired", claimed + timedelta(minutes=70), held(who, 1), {"status": "open"})
            event(tid, who, "revived", claimed + timedelta(minutes=80), {"status": "open"}, held(who, 1))
        add_note(tid, who, "report", f"PR #{pr} ready", done - timedelta(minutes=30))
        event(tid, "mac:orch-ad", "closed", done, held(who, 1), {"status": "closed", "outcome": "done"})
        if audited:
            a = tasks[f"mus-{21 + i}"]
            a.update(title=f"Audit PR #{pr}: closed work", labels=["audit"])
            close(a["id"], "debian:pr66-audit", done - timedelta(minutes=10), "Audit passed.")
            record_links[tid] = [{"kind": "relates_to", "from": a["id"], "to": tid}]

    for a, model in [("mac:k11-contract", "opus 5.5"), ("mac:k12-old", "opus 5.5"),
                     ("debian:k13-problems", "opus 5.5"), ("debian:pr66-audit", "opus 5.5")]:
        snap["agents"]["answered"]["agents"].append(
            agent(a, "claude", 60 * 30, launcher="rex-agent", model=model, first_days=6))
    snap["agents"]["answered"]["agents"].sort(key=lambda v: (v["machine"], v["name"]))
    # Your notice of mus-74's close, unread.
    snap["you"]["inbox"]["answered"]["notices"].append(
        {"agent": "mac:human", "number": 1990, "kind": "closed", "task": "mus-74",
         "created_at": ts(at_clock(16, 12)), "summary": "mus-74: closed (done)"})
    snap["you"]["inbox"]["answered"]["notices"].sort(key=lambda n: n["number"])

    read = ({"mus-74", "mus-88", "mus-60", "mus-62", "mus-63", "mus-64", "mus-19"} if focus[0] == "agent"
            else {"mus-74", "mus-80"})
    out = []
    for tid in sorted(read):
        d = details[tid]
        links = k11_links if tid == "mus-74" else record_links.get(tid, [])
        if tid == "mus-80":
            links = [{"kind": "relates_to", "from": "mus-80", "to": "mus-74"}]
        tasks[tid]["rev"] = 3 + len(d["events"])
        out.append({"task": tasks[tid], "links": links, "notes": d["notes"], "events": d["events"]})
    for d in snap["details"]:
        d["task"] = tasks[d["task"]["id"]]
        if d["task"]["id"] in details:
            d["notes"] = details[d["task"]["id"]]["notes"]
    snap["dossiers"] = {"focus": {focus[0]: focus[1]}, "at": ts(ago(seconds=2)), "details": out}
    return snap


# Wireframe 12's claims: (task, title, agent, kind, model, launcher, claimed min ago,
# lease left min, notes as (min ago, kind, body)).
TEAM_CLAIMS = [
    ("app-41", "Login rate limits", "mac:app-login", "claude", "sonnet 5.5", "rex-agent", 62, 11,
     [(4, "progress", "limiter wired per account; 12/12 tests pass")]),
    ("app-44", "CSV export of invoices", "mac:app-csv", "codex", "gpt-5.6", "rex-agent", 48, 9,
     [(7, "progress", "streaming writer; 3 of 5 steps")]),
    ("app-47", "Audit PR #212: login limits", "mac:pr212-audit", "claude", "opus 5.5", "rex-agent", 25, 13,
     [(2, "finding", "limiter keyed by IP only; must-fix")]),
    ("ops-17", "Rotate nightly backups", "build-box:ops-backup", "claude", "sonnet 5.5", "rex-agent", 57, 12,
     [(6, "progress", "keep 14 dailies and 8 weeklies; dry run ok")]),
    ("ops-19", "Renew TLS certificates", "build-box:ops-tls", "codex", "gpt-5.6", "muster-run", 71, 10,
     [(21, "report", "PR #88 opened; CI green; awaiting a reply")]),
    ("ops-21", "Disk alerts to the pager", "build-box:ops-alerts", "agy", "gemini 3 pro", "rex-agent", 66, 8,
     [(34, "progress", "thresholds drafted; asked which rota (ops-15)")]),
    ("web-9", "Dark mode toggle", "build-box:web-theme", "claude", "sonnet 5.5", "rex-agent", 40, 14,
     [(3, "progress", "colours moved to CSS variables; both themes pass")]),
    ("web-12", "Form validation messages", "mac:web-forms", "claude", "sonnet 5.5", "rex-agent", 33, 6,
     [(1, "progress", "9 of 14 fields; aria-live next")]),
]

# Its workers with no claim: (task, agent, kind, model, seen min ago, how the task stands,
# the task's last change in min ago).
TEAM_PAST = [
    ("app-38", "mac:app-onboard", "agy", "gemini 3 pro", 4, "closed", 11),
    ("app-33", "mac:app-search", "claude", "sonnet 5.5", 2 * 24 * 60, "closed", 2 * 24 * 60),
    ("app-35", "mac:app-i18n", "codex", "gpt-5.6", 2 * 24 * 60 + 90, "closed", 2 * 24 * 60 + 90),
    ("web-7", "build-box:web-perf", "codex", "gpt-5.6", 7, "open", 7),
    ("web-4", "build-box:web-seo", "claude", "sonnet 5.5", 24 * 60 + 30, "closed", 24 * 60 + 30),
]


def watching(view, *projects, every=False):
    view["watching"] = sorted(projects)
    view["watching_every_project"] = every
    return view


def agents_world():
    global NOW
    was, NOW = NOW, datetime(2026, 12, 14, 17, 42, 8, tzinfo=timezone.utc)
    snap = world(on_you=False)
    tasks, details, ready = [], [], []
    keys = [("app", "Shop app"), ("ops", "Operations"), ("uwb", "UWB positioning"), ("web", "Website")]
    for tid, title, aid, _kind, _model, _launcher, claimed, left, notes in TEAM_CLAIMS:
        tasks.append(task(tid, title, "in_progress", claim=claim(aid, claimed, left), updated=ago(minutes=1)))
        details.append({"task": tasks[-1], "links": [],
                        "notes": [note(tid, aid, k, b, m) for m, k, b in notes]})
    for tid, aid, _kind, _model, _seen, status, changed in TEAM_PAST:
        extra = {"outcome": "done"} if status == "closed" else {}
        tasks.append(task(tid, f"work of {aid}", status, updated=ago(minutes=changed),
                          last_claim={"agent": aid, "epoch": 1, "ended": "released"}, **extra))
    blocked = task("ops-15", "Which on-call rota do disk alerts page?", "blocked",
                   blocked={"reason": "Which rota should the disk alerts page: the platform's or the app's?",
                            "on": "person", "since": ts(ago(minutes=30))},
                   updated=ago(minutes=30))
    tasks.append(blocked)
    details.append({"task": blocked, "links": [], "notes": []})
    for key, n in [("app", 4), ("ops", 2), ("web", 1), ("uwb", 2)]:
        for i in range(n):
            tid = f"{key}-{60 + i}"
            tasks.append(task(tid, f"ready work {i}", "open"))
            ready.append(tid)

    views = [
        watching(agent("mac:orchestrator", "claude", 1, model="opus 5.5", first_days=1), "app", "web"),
        watching(agent("build-box:orchestrator", "claude", 3, model="opus 5.5", first_days=3), "ops", "web"),
        # Other sessions: quiet, their subscriptions outliving them; the first is `uwb`'s.
        watching(agent("mac:orch-ad", "claude", 5 * 24 * 60, model="opus 5.5", first_days=20), "uwb"),
        watching(agent("mac:orch-7f", "claude", 3 * 24 * 60, model="opus 5.5", first_days=4), "app"),
        watching(agent("build-box:night-run", "codex", 4 * 24 * 60, model="gpt-5.6", first_days=5), "ops"),
        watching(agent("mac:human", "human", 38, first_days=40)),
        watching(agent("mac:muster-ui", "other", 0, first_days=30)),
        watching(agent("mac:muster-host", "other", 1, first_days=30)),
        watching(agent("build-box:muster-host", "other", 1, first_days=30)),
        watching(agent("mac:scratch-1", "other", 22)),
    ]
    for tid, _title, aid, kind, model, launcher, _claimed, _left, notes in TEAM_CLAIMS:
        views.append(watching(agent(aid, kind, min(m for m, _k, _b in notes), claims=[tid],
                                    launcher=launcher, model=model)))
    for _tid, aid, kind, model, seen, _status, _changed in TEAM_PAST:
        views.append(watching(agent(aid, kind, seen, launcher="rex-agent", model=model, first_days=6)))
    views.sort(key=lambda a: (a["machine"], a["name"]))

    snap.update(
        projects=[{"key": k, "name": n, "repos": [], "next_number": 400, "created_at": ts(ago(days=40))}
                  for k, n in keys],
        tasks=tasks,
        ready=ready,
        details=details,
        you=you(False),
        agents={"answered": {"agents": views}},
    )
    NOW = was
    return snap


# Wireframe 13's `app`: (id, title, what it is under, its kind, what more it has). The closed
# work of each epic is added by `done`.
PLAN = [
    ("app-1", "App", None, "epic", {}),
    ("app-2", "Phase 1: one gateway", "app-1", "epic",
     {"status": "closed", "outcome": "done", "acceptance": ["one gateway ran a week with no lost frame"]}),
    ("app-3", "Phase 2: every gateway", "app-1", "epic",
     {"acceptance": ["no frame lost in 24 h at 40 tags", "a gateway swapped with no config change"]}),
    ("app-4", "Phase 3: remote updates", "app-1", "epic",
     {"acceptance": ["an update rolled back by itself", "signed images only"]}),
    ("app-5", "Later", "app-1", "epic", {"until": "2027-03-01T00:00:00.000000000Z"}),
    ("app-6", "Upkeep", "app-1", "epic", {}),
    ("app-20", "Importer", "app-3", "epic", {}),
    ("app-21", "Frame path", "app-3", "epic", {}),
    ("app-22", "Rollout", "app-3", "epic", {}),
    ("app-41", "Move frames off the interrupt", "app-21", "task", {"held": ("mac:app-frames", 192, 11)}),
    ("app-44", "Ring buffer sizes", "app-21", "task", {"held": ("build-box:app-ring", 48, 9)}),
    ("app-45", "Pick the radio", "app-21", "task", {"on_you": (212, "Which radio: the sub-GHz one, or the 2.4 GHz one?")}),
    ("app-46", "Drop counters", "app-21", "task", {"ready": True}),
    ("app-38", "Frame path rewrite", "app-21", "task", {"status": "closed", "outcome": "superseded"}),
    ("app-39", "Poll the tags", "app-21", "task", {"status": "closed", "outcome": "wontfix"}),
    ("app-47", "Swap script", "app-22", "task", {}),
    ("app-48", "Fallback path", "app-22", "task", {"quiet": 16}),
    ("app-49", "Roll back by hand", "app-22", "task", {}),
    ("app-50", "Swap drill", "app-22", "task", {}),
    ("app-51", "Runbook for a swap", "app-22", "task", {}),
    *[(f"app-{n}", title, "app-4", "task", {}) for n, title in enumerate(
        ["Update server", "Signed images", "Staged rollout", "Roll back an update", "Update over the mesh",
         "Version in the heartbeat", "Update window"], 31)],
    *[(f"app-{n}", title, "app-5", "task", {}) for n, title in enumerate(
        ["Mesh relays", "Battery tags", "A phone app", "Tag groups", "Heat maps", "Zones", "Exports", "Webhooks",
         "Floor plans", "Tag names", "Alarms"], 80)],
    ("app-60", "Flaky CI test", "app-6", "task", {"held": ("mac:app-ci", 31, 13)}),
    ("app-61", "Bump the TLS crate", "app-6", "task", {"ready": True}),
    ("app-63", "Log line on boot", None, "task", {"ready": True}),
    ("app-64", "Typo in the wizard", None, "task", {"ready": True, "by": "mac:human"}),
    ("app-66", "Retry on a lost ack", None, "task", {}),
    ("app-70", "Audit PR #212: Move frames off the interrupt", None, "task", {"held": ("mac:pr212-audit", 26, 12)}),
    ("ops-1", "Operations", None, "epic", {}),
    ("ops-2", "Phase 1: backups proven", "ops-1", "epic", {"acceptance": ["a restore every week for a month"]}),
    ("ops-3", "Phase 2: alerts", "ops-1", "epic", {"acceptance": ["every alert has an owner"]}),
    ("ops-17", "Rotate nightly backups", "ops-2", "task", {"held": ("build-box:ops-backup", 57, 12)}),
    ("ops-19", "Renew TLS certificates", "ops-2", "task", {"held": ("build-box:ops-tls", 71, 10)}),
    ("ops-31", "Restore drill", "ops-2", "task", {"ready": True}),
    ("ops-32", "Who owns which alert", "ops-3", "task", {}),
    ("lab-1", "Lab bench", None, "epic", {}),
    ("lab-2", "Phase 1: one bench", "lab-1", "epic", {"status": "closed", "outcome": "done", "acceptance": ["it runs"]}),
    ("lab-3", "Phase 2: two rooms", "lab-1", "epic", {"status": "closed", "outcome": "done", "acceptance": ["both run"]}),
    ("lab-4", "Phase 3: field trial", "lab-1", "epic", {"acceptance": ["a week outdoors"]}),
    ("lab-88", "Cable the rig", "lab-4", "task", {"ready": True, "quiet": 20}),
    ("lab-89", "Book the field", "lab-4", "task", {"ready": True, "quiet": 20}),
    *[(f"lab-{n}", f"Trial day {n - 89}", "lab-4", "task", {}) for n in range(90, 94)],
    *[(f"web-{n}", f"Page {n}", None, "task", {"ready": n < 4}) for n in range(1, 13)],
]
# The closed work: what it is under, its first number, how much is done, and how much dropped.
DONE = [("app-2", 101, 31, 2), ("app-3", 150, 0, 0), ("app-20", 161, 6, 0), ("app-21", 171, 3, 0), ("app-6", 181, 24, 0),
        ("ops-2", 101, 11, 0), ("lab-2", 101, 2, 0), ("lab-3", 111, 2, 0), ("lab-4", 121, 4, 0)]
PLAN_BLOCKS = [("app-45", "app-47"), ("app-47", "app-48"), ("app-48", "app-49"), ("app-47", "app-50"), ("app-50", "app-51"),
               *[("app-47", f"app-{n}") for n in range(31, 38)], ("app-61", "app-66"), ("ops-31", "ops-32"),
               *[("lab-88", f"lab-{n}") for n in range(90, 94)], *[("web-1", f"web-{n}") for n in range(4, 13)]]
# Work found on the way, linked to the task it was found in.
PLAN_RELATES = [("app-63", "app-41"), ("app-66", "app-44")]


def roadmap_world():
    global NOW
    was, NOW = NOW, datetime(2026, 12, 30, 17, 42, 8, tzinfo=timezone.utc)
    snap = world(on_you=False)
    tasks, details, ready, links = [], [], [], []
    for tid, title, parent, kind, more in PLAN:
        extra = {k: more[k] for k in ("outcome", "acceptance") if k in more}
        status = more.get("status", "open")
        if "held" in more:
            holder, claimed, left = more["held"]
            status = "in_progress"
            extra.update(claim=claim(holder, claimed, left))
        if "on_you" in more:
            since, reason = more["on_you"]
            status = "blocked"
            extra.update(blocked={"reason": reason, "on": "person", "since": ts(ago(minutes=since))})
        if "until" in more:
            extra["defer_until"] = more["until"]
        if "by" in more:
            extra["created_by"] = more["by"]
        quiet = ago(days=more["quiet"]) if "quiet" in more else ago(hours=5)
        tasks.append(task(tid, title, status, kind=kind, updated=quiet, **extra))
        if more.get("ready"):
            ready.append(tid)
        if parent:
            links.append({"kind": "parent_of", "from": parent, "to": tid})
    for epic, first, done, dropped in DONE:
        key = epic.split("-")[0]
        for i in range(done + dropped):
            tid = f"{key}-{first + i}"
            tasks.append(task(tid, f"closed work {i + 1}", "closed", outcome="done" if i < done else "wontfix",
                              updated=ago(days=15 + i)))
            links.append({"kind": "parent_of", "from": epic, "to": tid})
    links += [{"kind": "blocks", "from": a, "to": b} for a, b in PLAN_BLOCKS]
    by_id = {t["id"]: t for t in tasks}

    orch = "mac:orchestrator"
    sha = HEADS["3f2a1c9"]
    by_id["app-41"]["procedure"] = run(
        "audit", {"build": 2, "ci": 2, "audit": 2}, 26,
        [("build", "mac:app-frames", 50, {"pr": 212, "head": sha, "branch": "agent/app-frames"}),
         ("ci", orch, 38, {"head": sha})], head="3f2a1c9", awaits="app-70")
    by_id["app-70"].update(serves={"task": "app-41", "step": "audit", "round": 2}, labels=["audit"])
    by_id["app-44"]["procedure"] = run("build", {"build": 1}, 48)
    by_id["app-60"]["procedure"] = run(
        "ci", {"build": 1, "ci": 1}, 9,
        [("build", "mac:app-ci", 9, {"pr": 214, "head": HEADS["9b04e77"], "branch": "agent/app-ci"})], head="9b04e77")
    by_id["ops-17"]["procedure"] = run("build", {"build": 1}, 57)
    # A change to a phase is the user's to decide, and is asked on the phase.
    by_id["app-3"]["decisions"] = [question(
        1, orch, "person", 4,
        "Move Rollout to Phase 3?\n\n- app-22 and its 5 tasks: Phase 2 to Phase 3\n- gate 2 moves with them",
        ["apply it", "leave it"])]

    for tid in ("app-3", "app-41", "app-44", "app-45", "app-60", "app-70", "ops-17", "ops-19"):
        t = by_id[tid]
        mine = [l for l in links if tid in (l["from"], l["to"])]
        mine += [{"kind": "relates_to", "from": a, "to": b} for a, b in PLAN_RELATES if tid in (a, b)]
        notes = [note(tid, t["claim"]["agent"], "progress", "on it", 6)] if "claim" in t else []
        details.append({"task": t, "links": mine, "notes": notes})

    def worker(aid, seen, tid, orchestrator, kind="claude"):
        view = watching(agent(aid, kind, seen, claims=[tid], launcher="rex-agent"))
        if orchestrator:
            view["orchestrator"] = orchestrator
        return view

    there = "build-box:orchestrator"
    views = [
        watching(agent(orch, "claude", 1, model="opus 5.5", first_days=1), "app", "web"),
        watching(agent(there, "claude", 3, model="opus 5.5", first_days=3), "ops"),
        watching(agent("mac:orch-lab", "claude", 5 * 24 * 60, model="opus 5.5", first_days=20), "lab"),
        watching(agent("mac:human", "human", 38, first_days=40)),
        watching(agent("mac:muster-ui", "other", 0, first_days=30)),
        worker("mac:app-frames", 4, "app-41", orch), worker("build-box:app-ring", 6, "app-44", orch, "codex"),
        worker("mac:app-ci", 2, "app-60", orch), worker("mac:pr212-audit", 2, "app-70", orch),
        worker("build-box:ops-backup", 5, "ops-17", there), worker("build-box:ops-tls", 7, "ops-19", None),
    ]
    views.sort(key=lambda a: (a["machine"], a["name"]))

    names = [("app", "App"), ("arc", "Archive"), ("lab", "Lab bench"), ("ops", "Operations"), ("web", "Web")]
    roots = {"app", "lab", "ops"}
    parents = {l["to"]: l["from"] for l in links if l["kind"] == "parent_of"}

    def epics_above(tid):
        while tid in parents:
            tid = parents[tid]
            yield tid

    reads = []
    for key, _ in names:
        mine = [t for t in tasks if t["id"].split("-")[0] == key]
        if not any(t["status"] != "closed" for t in mine):
            continue
        counts = {t["id"]: [0, 0] for t in mine if t["kind"] == "epic"}
        for t in mine:
            for epic in epics_above(t["id"]) if t["kind"] != "epic" else ():
                counts[epic][0] += t["status"] == "closed"
                counts[epic][1] += 1
        reads.append({"project": key, "at": ts(ago(seconds=2)), "hops": 2, "revs": {t["id"]: t["rev"] for t in mine},
                      "links": [l for l in links if l["from"].split("-")[0] == key], "epics": counts})
    yours = you(False)
    yours["last_read"] = {"agent": "mac:human", "number": 40, "kind": "closed", "task": "app-2",
                          "created_at": "2026-12-16T09:00:00.000000000Z", "summary": "app-2: closed (done)"}
    snap.update(
        projects=[{"key": k, "name": n, "repos": [], "next_number": 400, "created_at": ts(ago(days=40)),
                   **({"roadmap": f"{k}-1"} if k in roots else {})} for k, n in names],
        tasks=tasks,
        ready=ready,
        details=details,
        procedures=[procedure("app", "pr", 3, PR_STEPS), procedure("ops", "pr", 3, PR_STEPS)],
        you=yours,
        agents={"answered": {"agents": views}},
        graph={"answered": {"at": ts(ago(seconds=2)), "projects": reads, "roots": [], "not_read": 0}},
    )
    NOW = was
    return snap


def main():
    needs = world(on_you=True)
    clear = world(on_you=False)
    stale = json.loads(json.dumps(clear))
    stale["answered_at"] = ts(ago(seconds=41))
    stale["failure"] = "musterd unreachable: connection refused"
    syl = since_you_left(needs)
    for name, snap in [("needs-you", needs), ("all-clear", clear), ("cannot-vouch", stale),
                       ("task-view", task_view(needs)), ("since-you-left", syl), ("graph", graph_world(needs)),
                       ("procedures", procedures_world(graph_world(needs))),
                       ("task-detail", detail_world(syl, ("task", "mus-74"))),
                       ("agent-detail", detail_world(syl, ("agent", "mac:r4-notifier"))),
                       ("agents", agents_world()), ("roadmap", roadmap_world())]:
        with open(f"{name}.json", "w") as f:
            json.dump(snap, f, separators=(",", ":"))
            f.write("\n")


if __name__ == "__main__":
    main()
