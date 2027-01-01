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


def gen(first, n, i, verb, at):
    return (f"OPTION IMPORT; INSERT INTO event array::map(<array>{first}..{first + n}, |$t| {{ id: type::record('event', "
            f"'e' + <string>$t + 'x{i}'), task: type::record('task', ['p' + <string>($t % 50), $t]), task_rev: {i + 1}u32, "
            f"task_seq: 0u16, actor: 'mac:a', machine: 'mac', verb: '{verb}', after: {{ status: 'closed', body: '{PAD}' }}, "
            f"at: {at} }}) RETURN NONE")


# Nine tasks in ten are 400 to 1100 days old and the rest young. `drained` is what an archive that
# took everything leaves: each old task's newest status event and a `placed` after it.
t0 = time.monotonic()
old = "time::now() - 400d - type::duration(<string>(($t * 7919) % 700) + 'd') + type::duration(<string>$t + 'ms')"
young = old.replace("400d", "0d").replace("% 700", "% 300")
cut = TASKS * 9 // 10
parts = []
for i, verb in enumerate(["created", "claimed", "closed", "placed"]):
    if SCENARIO == "drained" and i < 2:
        parts += [(f, i, verb, young) for f in range(cut, TASKS, 10000)]
    else:
        parts += [(f, i, verb, old if f < cut else young) for f in range(0, TASKS, 10000)]
for f, i, verb, at in parts:
    sql(gen(f, 10000, i, verb, at))
print(f"seeded in {time.monotonic() - t0:.0f} s", flush=True)
timed("count of events", "SELECT VALUE count() FROM event GROUP ALL", lambda r: r[0])

MARK = "CREATE event_archive:run SET cutoff = time::now() - 365d - 1s RETURN NONE;"


def delete(name, ts, i, mark="", sweep="DELETE event_archive:run RETURN NONE;"):
    timed(f"{name}, delete {len(ts)}", f"BEGIN; {MARK} {mark} DELETE [{', '.join(f'event:e{t}x{i}' for t in ts)}] "
          f"RETURN VALUE record::id($before.id) TIMEOUT 30s; {sweep} COMMIT;",
          lambda r: [len(x) for x in r if isinstance(x, list) and x])


ROW = "id, record::id(id) AS key, at, verb, task, task_rev, task_seq"
ORDER = "ORDER BY task, task_rev, task_seq"


def plan(label, q):
    r = sql("EXPLAIN ANALYZE " + q)[0]
    lines = [x.strip() for x in r.splitlines() if "Scan" in x or "Sort" in x or "Total" in x]
    print(f"          {label}: " + " | ".join(lines[:2] + lines[-2:])[:600], flush=True)


one = TASKS // 2 + 1
plan("one task", f"SELECT {ROW} FROM event WHERE task = task:['p{one % 50}', {one}]")
plan("one task, its newest", f"SELECT {ROW} FROM event WHERE task = task:['p{one % 50}', {one}] ORDER BY task_rev DESC, task_seq DESC LIMIT 1")
plan("one range", f"SELECT {ROW} FROM event WHERE task >= task:['p7', {TASKS // 2}] {ORDER} LIMIT 1000 START 2")
plan("one thousand ids", f"SELECT {ROW} FROM [{', '.join(f'event:e{x}x3' for x in range(one, one + 1000))}]")
sql("OPTION IMPORT; INSERT INTO event [" + ",".join(f"{{ id: event:n{i}, actor: 'a', machine: 'm', verb: 'expired', at: time::now() - 500d }}" for i in range(50)) + "] RETURN NONE")
NOTASK = f"SELECT {ROW} FROM event WHERE task = NONE AND at < time::now() - 365d ORDER BY at, id LIMIT 1001"
plan("no task", NOTASK)
timed("events of no task", NOTASK)
timed("tasks' events, 500 by IN", f"SELECT {ROW} FROM event WHERE task IN [{', '.join(f'task:[{chr(39)}p{x % 50}{chr(39)}, {x}]' for x in range(one, one + 500))}]")

for page in (1000, 5000):
    at, skip, n, pages = "task:['', 0]", 0, 0, 0
    begun = time.monotonic()
    while time.monotonic() - begun < 20:
        rows = sql(f"SELECT {ROW} FROM event WHERE task >= {at} {ORDER} LIMIT {page} START {skip}")[0]
        n, pages = n + len(rows), pages + 1
        if len(rows) < page:
            break
        tail = sum(r["task"] == rows[-1]["task"] for r in rows)
        at, skip = rows[-1]["task"], tail
    print(f"{time.monotonic() - begun:9.3f} s  walk by task, pages of {page}: {n} events in {pages} pages", flush=True)

if SCENARIO == "first":
    delete("guard today", [222222 % TASKS], 0)
    delete("guard today", [333333 % TASKS, 123456 % TASKS, 65432 % TASKS], 0)

if SCENARIO == "first":
    sql("DEFINE FIELD later ON event_archive TYPE option<array<record<event>>>")
    W = "type::record('event_archive', record::id($before.task)).later"

    def wit(v=None):
        return (f"(SELECT VALUE id FROM {W} WHERE task = $before.task{f' AND verb IN {v}' if v else ''} AND (task_rev > "
                "$before.task_rev OR (task_rev = $before.task_rev AND task_seq > $before.task_seq))) != []")

    sql(GUARD.format(superseded(wit, "$before.")))
    for base in (TASKS // 5, TASKS // 2):
        for n in (1, 500):
            ts = list(range(base + n, base + 2 * n))
            mark = "INSERT INTO event_archive [" + ", ".join(
                f"{{ id: ['p{t % 50}', {t}], cutoff: time::now(), later: [event:e{t}x3, event:e{t}x2] }}" for t in ts) + "] RETURN NONE;"
            delete("guard by the named events", ts, 0, mark, "DELETE event_archive RETURN NONE;")
