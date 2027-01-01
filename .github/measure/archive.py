"""TEMPORARY: times the event archive's statements at N4's scale on SurrealDB 4.0.1."""
import base64, glob, json, re, sys, time, urllib.request
from concurrent.futures import ThreadPoolExecutor

PORT, PW, SCENARIO, TASKS = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
AUTH = "Basic " + base64.b64encode(f"root:{PW}".encode()).decode()


def sql(q, db=True, timeout=900):
    h = {"Accept": "application/json", "Authorization": AUTH}
    if db:
        h.update({"surreal-ns": "muster", "surreal-db": "main"})
    r = urllib.request.Request(f"http://127.0.0.1:{PORT}/sql", data=q.encode(), headers=h)
    out = json.loads(urllib.request.urlopen(r, timeout=timeout).read())
    for o in out:
        if o["status"] != "OK":
            raise RuntimeError(str([x.get("result") for x in out if x["status"] != "OK"])[:400])
    return [o["result"] for o in out]


def timed(label, q, show=lambda r: len(r[-1]) if isinstance(r[-1], list) else r[-1]):
    t = time.monotonic()
    try:
        r = sql(q)
        said = show(r)
    except Exception as e:  # noqa: BLE001
        r, said = None, f"ERROR {e}"
    print(f"{time.monotonic() - t:9.3f} s  {label}: {said}", flush=True)
    return r


STATUS = "['created','claimed','revived','released','expired','closed','blocked','unblocked','reopened']"
RUN = "['procedure_started','step_reported','step_passed','step_failed','step_reset','step_breached','procedure_detached','procedure_ended']"
DEC = "['decision_raised','decision_answered']"
PLACED = "['placed']"


def old(p, verbs=None):
    v = f" AND verb IN {verbs}" if verbs else ""
    return (f"(SELECT VALUE id FROM event WHERE task = {p}.task{v} AND (task_rev > {p}.task_rev OR "
            f"(task_rev = {p}.task_rev AND task_seq > {p}.task_seq)) LIMIT 1) != []")


def new(p, verbs=None, row=""):
    v = f" AND verb IN {verbs}" if verbs else ""
    return (f"(SELECT VALUE [task_rev, task_seq] FROM event WHERE task = {p}.task{v} "
            f"ORDER BY task_rev DESC, task_seq DESC LIMIT 1)[0] > [{row}task_rev, {row}task_seq]")


def superseded(f, row=""):
    return f() + "".join(f" AND ({row}verb NOT IN {v} OR {f(v)})" for v in (STATUS, RUN, DEC, PLACED))


OLD = superseded(lambda v=None: old("$parent", v))
NEW = superseded(lambda v=None: new("$parent", v))
SEL = "SELECT id, at FROM event WHERE at < time::now() - 365d AND (task = NONE OR ({})) ORDER BY at, id LIMIT 1001 TIMEOUT 20s"
RET = "SELECT VALUE record::id(id) FROM {} WHERE at >= time::now() - 365d OR (task != NONE AND !({})) LIMIT 1 TIMEOUT 20s"
GUARD = """DEFINE EVENT OVERWRITE append_only ON event WHEN $event = 'UPDATE' OR ($event = 'DELETE' AND !(
 $before.at < event_archive:run.cutoff AND event_archive:run.cutoff <= time::now() - 365d
 AND event_archive:run.cutoff > time::now() - 365d - 1m AND ($before.task = NONE OR ({}))))
 THEN {{ THROW 'events are append-only' }}"""
GUARDS = {
    "guard today": superseded(lambda v=None: old("$before", v), "$before."),
    "guard newest by $before": superseded(lambda v=None: new("$before", v, "$before."), "$before."),
    "guard newest by $parent": f"(SELECT VALUE {NEW} FROM [{{ task: $before.task, verb: $before.verb, "
                               "task_rev: $before.task_rev, task_seq: $before.task_seq }])[0]",
}

sql("DEFINE NAMESPACE muster; USE NS muster; DEFINE DATABASE main STRICT;", db=False)
for f in sorted(glob.glob("schema/migrations/*.surql")):
    for part in re.split(r"(?m)^-- muster: next request\s*$", open(f).read()):
        if any(l.strip() and not l.strip().startswith("--") for l in part.splitlines()):
            sql(part)

PAD = "a note of some length " * 10


def rows(first, n):
    """`n` tasks' events: 9 in 10 tasks are 400 to 1100 days old, the rest under a year."""
    out = []
    for t in range(first, first + n):
        young = t % 10 == 0
        base = (t * 7919) % 300 if young else 400 + (t * 7919) % 700
        verbs = ["created", "claimed", "closed"]
        if t % 5 == 1:
            verbs.insert(1, "placed")
        if SCENARIO == "drained" and not young:
            # What a drained archive leaves: the newest event, here a `placed`, and the newest
            # that records the status. One task in 500 has an event left to take.
            verbs = ["closed", "placed"] if t % 500 else ["created", "closed", "placed"]
        for i, verb in enumerate(verbs):
            out.append(f"{{id: event:e{t}x{i}, task: task:['p{t % 50:02}', {t}], task_rev: {i + 1}u32, task_seq: 0u16, "
                       f"actor: 'mac:a', machine: 'mac', verb: '{verb}', after: {{status: 'closed', body: '{PAD}'}}, "
                       f"at: time::now() - {base}d + {i * 60 + t % 50}s}}")
    return out


def insert(first):
    q = f"OPTION IMPORT; INSERT INTO event [{','.join(rows(first, 500))}] RETURN NONE;"
    for _ in range(50):
        try:
            return sql(q)
        except RuntimeError as e:
            if "retried" not in str(e):
                raise


t0 = time.monotonic()
with ThreadPoolExecutor(4) as pool:
    list(pool.map(insert, range(1, TASKS + 1, 500)))
print(f"seeded in {time.monotonic() - t0:.0f} s", flush=True)
timed("count of events", "SELECT VALUE count() FROM event GROUP ALL", lambda r: r[0])


def ids(lo, n, i=0):
    """`n` archivable events of old tasks from number `lo` on."""
    step = 500 if SCENARIO == "drained" else 1
    found, t = [], lo * step
    while len(found) < n:
        t += step
        if t % 10 or step == 500:
            found.append(f"event:e{t}x{i}")
    return "[" + ", ".join(found) + "]"


timed("selection today", SEL.format(OLD))
timed("selection newest, no index", SEL.format(NEW))
if SCENARIO == "first":
    timed("check today, 1 id", RET.format(ids(0, 1), OLD))
    timed("check today, 20 ids", RET.format(ids(0, 20), OLD))
    timed("check newest, 1 id", RET.format(ids(0, 1), NEW))
    timed("check newest, 500 ids", RET.format(ids(0, 500), NEW))

at = 1000
for name, guard in GUARDS.items():
    if SCENARIO != "first":
        break
    sql(GUARD.format(guard))
    for n in (1, 10, 500):
        if n == 500 and name == "guard today":
            continue
        took = time.monotonic()
        timed(f"{name}, delete {n}", "BEGIN; CREATE event_archive:run SET cutoff = time::now() - 365d - 1s RETURN NONE; "
              f"DELETE {ids(at, n)} RETURN VALUE record::id($before.id) TIMEOUT 20s; DELETE event_archive:run RETURN NONE; COMMIT;",
              lambda r: [len(x) if isinstance(x, list) else x for x in r])
        at += 2 * n
        if time.monotonic() - took > 15:
            break

timed("define index event_at", "DEFINE INDEX event_at ON event FIELDS at")
while True:
    info = sql("INFO FOR INDEX event_at ON event")[0]
    if "ready" in json.dumps(info):
        break
    time.sleep(0.5)
print("index ready", json.dumps(info)[:300], flush=True)
timed("selection today, index", SEL.format(OLD))
timed("selection newest, index", SEL.format(NEW))
timed("selection newest, index, again", SEL.format(NEW))

for size in (1000, 5000):
    for label, what in (("keys", "id, at, verb, task, task_rev, task_seq"), ("judged", f"id, at, (task = NONE OR ({NEW})) AS old")):
        last, n, t = "d'2000-01-01T00:00:00Z'", 0, time.monotonic()
        for _ in range(20 if size == 5000 else 10):
            r = sql(f"SELECT {what} FROM event WHERE at >= {last} AND at < time::now() - 365d ORDER BY at, id LIMIT {size}")[0]
            n += len(r)
            if len(r) < size:
                break
            last = f"d'{r[-1]['at']}'"
        print(f"{time.monotonic() - t:9.3f} s  pages of {size} {label}: {n} events", flush=True)
timed("young events through the index", "SELECT VALUE count() FROM event WHERE at < time::now() - 365d GROUP ALL", lambda r: r[0])
