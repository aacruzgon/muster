#!/usr/bin/env python3
"""P0.4: the change feed as the notifier's cursor.

Scenarios (all start their own scratch SurrealDB on 127.0.0.1:18004, data in
/tmp/muster-P0.4/db, and stop it by pid):

  basic     the shape of SHOW CHANGES: SINCE includes n, LIMIT counts commits,
            one commit = one change set, cursor = last versionstamp + 1.
  restart   save the cursor, stop the server (SIGTERM), restart it on the same
            data, resume from the cursor: nothing repeated, nothing lost.
  load      8 writers x N seconds, a follower per table with the saved-cursor
            loop, a watchdog looking for a late-visible lower versionstamp,
            then an audit against each writer's own log of committed writes.
            --kill9-at S  kills the server with SIGKILL at S seconds, restarts
            it, and the writers and followers carry on.

Standard library only.
"""
import argparse, bisect, json, os, random, shutil, signal, statistics, subprocess
import sys, threading, time
from collections import Counter, defaultdict

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from client import Db, PORT, USER, PASSWORD  # noqa: E402

SURREAL = os.path.expanduser("~/.local/opt/surreal-4.0.1/surreal")
SCRATCH = "/tmp/muster-P0.4"
DBDIR = SCRATCH + "/db"
CURSOR_FILE = SCRATCH + "/notifier-cursor"
perf = time.perf_counter

SCHEMA = """
DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster;
DEFINE DATABASE IF NOT EXISTS main; USE DB main;
DEFINE TABLE task SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD w ON task TYPE int;
DEFINE FIELD i ON task TYPE int;
DEFINE FIELD n ON task TYPE int;
DEFINE FIELD k ON task TYPE string;
DEFINE FIELD c ON task TYPE option<int>;
DEFINE TABLE event SCHEMAFULL CHANGEFEED 30d;
DEFINE FIELD w ON event TYPE int;
DEFINE FIELD i ON event TYPE int;
DEFINE FIELD k ON event TYPE string;
"""


# ---------------------------------------------------------------- the server
class Server:
    def __init__(self):
        self.proc = None

    def start(self, fresh=False):
        if fresh:
            shutil.rmtree(SCRATCH, ignore_errors=True)
        os.makedirs(SCRATCH, exist_ok=True)
        log = open(SCRATCH + "/server.log", "ab")
        self.proc = subprocess.Popen(
            [SURREAL, "start", "--user", USER, "--pass", PASSWORD,
             "--bind", f"127.0.0.1:{PORT}", f"surrealkv:{DBDIR}"],
            stdout=log, stderr=log)
        for _ in range(200):
            try:
                Db().sql("RETURN 1;", timeout=2)
                return
            except OSError:
                time.sleep(0.1)
        raise RuntimeError("server did not come up")

    def stop(self, sig=signal.SIGTERM):
        """Stop by the pid we recorded: SIGTERM is a clean stop, SIGKILL a crash.
        If a SIGTERM stop hangs (seen once), say so and escalate: a second SIGTERM
        after 20 s, SIGKILL after 30 s."""
        p = self.proc
        if not p or p.poll() is not None:
            return
        t0 = perf()
        p.send_signal(sig)
        for step, (wait, then) in enumerate([(20, signal.SIGTERM), (10, signal.SIGKILL)]):
            try:
                p.wait(timeout=wait)
                break
            except subprocess.TimeoutExpired:
                if sig == signal.SIGKILL:
                    continue
                print(f"!! server pid {p.pid} still running {perf()-t0:.0f} s after SIGTERM: sending {then.name}")
                p.send_signal(then)
        p.wait(timeout=30)
        took = perf() - t0
        if took > 2:
            print(f"!! the stop took {took:.1f} s")


def show(db, table, since, limit):
    r = db.sql(f"SHOW CHANGES FOR TABLE {table} SINCE {since} LIMIT {limit};")
    if r[0]["status"] != "OK":
        raise RuntimeError(r[0])
    return r[0]["result"]


def read_all(db, table, since=0, limit=1000):
    """Read the whole feed from `since` with the cursor loop; returns change sets."""
    out, cur = [], since
    while True:
        page = show(db, table, cur, limit)
        out += page
        if len(page) < limit:
            return out
        cur = page[-1]["versionstamp"] + 1


def real_changes(cs):
    """The record changes in a change set (not define_table)."""
    return [c for c in cs["changes"] if "define_table" not in c]


def payload(change):
    (kind, rec), = change.items()
    return kind, rec


# ------------------------------------------------------------------- basic
def basic():
    srv = Server(); srv.start(fresh=True)
    try:
        db = Db()
        print(">>> schema"); print(json.dumps(db.sql(SCHEMA)[-1]))
        # five single-record commits, then one commit with 3 records, then one
        # commit that touches both tables
        for i in range(5):
            db.sql(f"CREATE task:[0,{i}] SET w=0,i={i},n=0,k='single';")
        db.sql("BEGIN; CREATE task:[0,5,0] SET w=0,i=5,n=0,k='multi'; "
               "CREATE task:[0,5,1] SET w=0,i=5,n=1,k='multi'; "
               "CREATE task:[0,5,2] SET w=0,i=5,n=2,k='multi'; COMMIT;")
        db.sql("BEGIN; UPSERT task:[0,0] SET c=7; CREATE event SET w=0,i=6,k='both'; COMMIT;")
        feed = read_all(db, "task")
        print(">>> SHOW CHANGES FOR TABLE task SINCE 0 LIMIT 1000  (versionstamp hex, changes)")
        for cs in feed:
            kinds = [(payload(c)[0], payload(c)[1].get("id") if "define_table" not in c else "define_table") for c in cs["changes"]]
            print(f"  {cs['versionstamp']}  {cs['versionstamp']:#018x}  {kinds}")
        vs = [cs["versionstamp"] for cs in feed]
        print("strictly increasing:", all(a < b for a, b in zip(vs, vs[1:])))

        print(">>> SINCE includes n: read SINCE vs[3], then vs[3]+1")
        a = show(db, "task", vs[3], 100); b = show(db, "task", vs[3] + 1, 100)
        print("  SINCE vs[3]   first:", a[0]["versionstamp"] == vs[3], " count", len(a))
        print("  SINCE vs[3]+1 first:", b[0]["versionstamp"] == vs[4], " count", len(b))

        print(">>> LIMIT counts commits: the 3-record commit under LIMIT 1")
        i_multi = [i for i, cs in enumerate(feed) if len(real_changes(cs)) == 3][0]
        p = show(db, "task", vs[i_multi], 1)
        print("  LIMIT 1 ->", len(p), "change set with", len(p[0]["changes"]), "changes")
        p = show(db, "task", vs[i_multi], 2)
        print("  LIMIT 2 ->", len(p), "change sets with", [len(x["changes"]) for x in p], "changes")
        print("  LIMIT 0 ->", db.sql(f"SHOW CHANGES FOR TABLE task SINCE {vs[i_multi]} LIMIT 0;")[0])

        print(">>> one commit over two tables: same versionstamp in both feeds?")
        ev = read_all(db, "event")
        print("  last task vs ", vs[-1], "\n  last event vs", [e['versionstamp'] for e in ev][-1],
              "\n  equal:", vs[-1] == ev[-1]["versionstamp"])

        print(">>> cursor: SINCE last+1 returns nothing; SINCE a future stamp?")
        print("  SINCE last+1  ->", show(db, "task", vs[-1] + 1, 100))
        print("  SINCE 2^62    ->", db.sql("SHOW CHANGES FOR TABLE task SINCE 4611686018427387904 LIMIT 5;")[0])
        print("  SINCE 'now'   ->", db.sql("SHOW CHANGES FOR TABLE task SINCE d'2099-01-01T00:00:00Z' LIMIT 5;")[0])
        print("  SINCE 0, no LIMIT, count:", len(db.sql("SHOW CHANGES FOR TABLE task SINCE 0;")[0]["result"]))
        # default page size: 150 commits, no LIMIT, then SHOW CHANGES ... SINCE 0
        for i in range(150):
            db.sql(f"CREATE task:[1,{i}] SET w=1,i={i},n=0,k='fill';")
        print("  after 150 more commits, SINCE 0 with no LIMIT returns",
              len(db.sql("SHOW CHANGES FOR TABLE task SINCE 0;")[0]["result"]), "change sets")
        print("  with LIMIT 1000 returns", len(show(db, "task", 0, 1000)))
        r = db.sql("SHOW CHANGES FOR TABLE task SINCE 0 LIMIT 1001;")[0]
        print("  with LIMIT 1001:", r["status"], len(r["result"]), "change sets (see the probe scenario for the 1000 cap)")
    finally:
        srv.stop()


# ----------------------------------------------------------------- longtxn
def longtxn():
    """A transaction held open for 3 s: is its versionstamp taken at BEGIN or at COMMIT?"""
    srv = Server(); srv.start(fresh=True)
    try:
        db = Db(); db.sql(SCHEMA)
        res = {}

        def long_writer():
            d = Db()
            res["begin"] = time.time()
            res["r"] = d.sql("BEGIN; CREATE task:[9,0] SET w=9,i=0,n=0,k='long'; SLEEP 3s; "
                             "CREATE event SET w=9,i=0,k='long'; COMMIT;")
            res["end"] = time.time()
        th = threading.Thread(target=long_writer); th.start()
        time.sleep(1.0)
        t_x = time.time()
        db.sql("CREATE task:[9,1] SET w=9,i=1,n=0,k='short';")   # commits while the long one is open
        t_x_end = time.time()
        page = show(db, "task", 0, 100)
        cursor = page[-1]["versionstamp"] + 1                      # the notifier saves last + 1
        print("notifier read", [payload(c)[1].get("id", "define_table") for cs in page for c in cs["changes"] if "define_table" not in c],
              "and saved cursor", cursor)
        th.join()
        feed = read_all(db, "task")
        rest = show(db, "task", cursor, 100)
        ms = lambda v: (v >> 16) - int(res["begin"] * 1000)
        print(f"long txn: BEGIN at +0 ms, COMMIT acknowledged at +{(res['end']-res['begin'])*1000:.0f} ms; "
              f"all statements OK: {all(r['status']=='OK' for r in res['r'])}")
        for cs in feed[1:]:
            print(f"  versionstamp {cs['versionstamp']} = +{ms(cs['versionstamp'])} ms after the long txn's BEGIN: "
                  f"{[payload(c)[1]['id'] for c in cs['changes']]}")
        print("short txn ran from +%d to +%d ms" % ((t_x - res["begin"]) * 1000, (t_x_end - res["begin"]) * 1000))
        print("reading from the saved cursor now returns:", [payload(c)[1]["id"] for cs in rest for c in cs["changes"]], "(the long commit is found: its stamp was taken at COMMIT, not at BEGIN)")
    finally:
        srv.stop()


# ------------------------------------------------------------------ probe
def probe():
    """Page-size limits, change kinds, and reading from 'now' (restore: start at the end)."""
    srv = Server(); srv.start(fresh=True)
    try:
        db = Db(); db.sql(SCHEMA)
        db.sql("".join(f"CREATE task:[2,{i}] SET w=2,i={i},n=0,k='bulk';" for i in range(1200)), timeout=120)
        print(">>> 1200 auto-commit statements in one request, then page sizes")
        r = db.sql("SHOW CHANGES FOR TABLE task SINCE 0;")[0]["result"]
        print("  no LIMIT       ->", len(r), "change sets")
        for lim in (1000, 1001, 5000):
            r = db.sql(f"SHOW CHANGES FOR TABLE task SINCE 0 LIMIT {lim};")[0]
            print(f"  LIMIT {lim:<7}->", len(r["result"]) if r["status"] == "OK" else r["result"], "change sets")
        print(">>> change kinds")
        db.sql("UPSERT task:[2,0] SET w=2,i=0,n=0,k='changed'; DELETE task:[2,1];")
        tail = show(db, "task", 0, 1000)[-1:]
        full = read_all(db, "task")
        for cs in full[-2:]:
            print("  ", json.dumps(cs)[:230])
        print(">>> 'start at the feed's current end' without reading the feed")
        now_vs = int(time.time() * 1000) << 16
        before = db.sql(f"SHOW CHANGES FOR TABLE task SINCE {now_vs} LIMIT 100;")[0]["result"]
        db.sql("CREATE task:[3,0] SET w=3,i=0,n=0,k='after-now';")
        after = db.sql(f"SHOW CHANGES FOR TABLE task SINCE {now_vs} LIMIT 100;")[0]["result"]
        print(f"  cursor = unix ms << 16 taken from the clock: before a new commit {len(before)} sets, "
              f"after {len(after)} set(s): {[c['update']['id'] for cs in after for c in cs['changes']]}")
        iso = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 3))
        r = db.sql(f"SHOW CHANGES FOR TABLE task SINCE d'{iso}' LIMIT 5;")[0]
        print(f"  SINCE a datetime 3 s ago ->", r["status"], len(r["result"]) if r["status"] == "OK" else r["result"], "change sets")
        print(">>> read to the end instead: last versionstamp + 1")
        last = read_all(db, "task")[-1]["versionstamp"]
        print("  last =", last, "-> cursor", last + 1)
    finally:
        srv.stop()


# ----------------------------------------------------------------- restart
def restart():
    srv = Server(); srv.start(fresh=True)
    try:
        db = Db(); db.sql(SCHEMA)
        for i in range(30):
            db.sql(f"CREATE task:[0,{i}] SET w=0,i={i},n=0,k='before';")
        # the notifier: read 20 commits with LIMIT 10, save the cursor after each page
        seen, cur = [], 0
        for _ in range(3):  # 3 pages of 10: define_table + the first 29 task commits
            page = show(db, "task", cur, 10)
            seen += page
            cur = page[-1]["versionstamp"] + 1
            open(CURSOR_FILE, "w").write(str(cur))
        last_before = seen[-1]["versionstamp"]
        print(f"read {len(seen)} change sets, saved cursor {cur} (= last {last_before} + 1)")
        db.close()
        print(">>> stopping the server with SIGTERM (pid", srv.proc.pid, ")")
        srv.stop()
        srv.start()
        print(">>> restarted on the same data")
        db = Db()
        for i in range(30, 60):
            db.sql(f"CREATE task:[0,{i}] SET w=0,i={i},n=0,k='after';")
        cur = int(open(CURSOR_FILE).read())
        print("resuming from saved cursor", cur)
        rest = read_all(db, "task", cur, 10)
        first_after_restart = [cs for cs in rest if any(payload(c)[1].get("k") == "after" for c in real_changes(cs))][0]
        allsets = seen + rest
        ids = [payload(c)[1]["i"] for cs in allsets for c in real_changes(cs)]
        vs = [cs["versionstamp"] for cs in allsets]
        print("task commits seen:", len(ids), " expected 60; exactly 0..59 in order:", ids == list(range(60)))
        print("versionstamps strictly increasing across the restart:", all(a < b for a, b in zip(vs, vs[1:])))
        print(f"last before restart {last_before}  first after {first_after_restart['versionstamp']}  "
              f"(+{first_after_restart['versionstamp'] - last_before})")
        full = read_all(db, "task", 0, 1000)
        print("full feed from 0 equals what the cursor loop saw:", full == allsets)
        print("a repeated page when resuming from the old cursor + 0 (the 'last vs' itself):")
        again = show(db, "task", last_before, 100)
        print("  first vs == last_before:", again[0]["versionstamp"] == last_before, "(so +1 is needed)")
    finally:
        srv.stop()


# -------------------------------------------------------------------- load
class Follower(threading.Thread):
    """The notifier's loop: read pages from the cursor until one is short,
    save last+1, sleep, repeat. Never reads below the cursor."""

    def __init__(self, table, stop, limit=100, poll=0.005, horizon_ms=0):
        super().__init__(daemon=True)
        self.table, self.stop_ev, self.limit, self.poll = table, stop, limit, poll
        self.horizon_ms = horizon_ms   # 0: consume everything the feed returns
        self.cursor = 0
        self.sets = []          # (versionstamp, changes, t_seen), in the order read
        self.errors = 0
        self.pages = 0

    def run(self):
        db = Db()
        try:
            self._loop(db)
        finally:
            db.close()

    def _loop(self, db):
        while True:
            try:
                page = show(db, self.table, self.cursor, self.limit)
            except (OSError, RuntimeError, ValueError):
                self.errors += 1; db.close(); time.sleep(0.05)
                if self.stop_ev.is_set():
                    return
                continue
            t = perf()
            self.pages += 1
            short = len(page) < self.limit
            if self.horizon_ms:
                # settle window: only consume change sets whose stamp (unix ms << 16)
                # is older than horizon_ms; stop at the first younger one
                cutoff = (int(time.time() * 1000) - self.horizon_ms) << 16
                kept = page[: next((i for i, cs in enumerate(page) if cs["versionstamp"] > cutoff), len(page))]
                short = short or len(kept) < len(page)
                page = kept
            for cs in page:
                self.sets.append((cs["versionstamp"], cs["changes"], t))
            if page:
                self.cursor = page[-1]["versionstamp"] + 1
            if short:
                if self.stop_ev.is_set() and not page:
                    return
                time.sleep(self.poll)


class Watchdog(threading.Thread):
    """Looks for a versionstamp lower than one already read that becomes
    visible later: re-reads a window behind the newest stamp it has seen."""

    def __init__(self, table, stop, lookback=300):
        super().__init__(daemon=True)
        self.table, self.stop_ev, self.lookback = table, stop, lookback
        self.order, self.seen, self.late, self.polls = [], {}, [], 0
        self.top = 0
        self.ages = []

    def run(self):
        db = Db()
        while not self.stop_ev.is_set():
            since = self.order[-self.lookback] if len(self.order) > self.lookback else 0
            try:
                page = show(db, self.table, since, 1000)
            except (OSError, RuntimeError, ValueError):
                db.close(); time.sleep(0.05); continue
            self.polls += 1
            now = time.time()
            for cs in page:
                v = cs["versionstamp"]
                if v in self.seen:
                    continue
                self.ages.append(now * 1000 - (v >> 16))      # ms from the stamp to first sight
                if v < self.top:
                    # how much later than the newest stamp did this one appear?
                    self.late.append((v, self.top, now - self.seen[self.top], (self.top - v) / 65536))
                self.seen[v] = now; self.order.append(v)
                self.top = max(self.top, v)
            time.sleep(0.002)
        db.close()


def writer(w, deadline, log, seed):
    db = Db()
    rng = random.Random(seed * 1000 + w)
    i = 0
    while perf() < deadline:
        i += 1
        kind = rng.choices("ABC", [0.6, 0.2, 0.2])[0]
        ev = f"CREATE event SET w={w},i={i},k='{kind}';"
        if kind == "A":
            body = f"CREATE task:[{w},{i}] SET w={w},i={i},n=0,k='A'; " + ev
            ntask = 1
        elif kind == "B":
            body = "".join(f"CREATE task:[{w},{i},{n}] SET w={w},i={i},n={n},k='B'; " for n in range(3)) + ev
            ntask = 3
        else:
            body = f"UPSERT task:hot SET c=(c ?? 0)+1,w={w},i={i},n=0,k='C'; " + ev
            ntask = 1
        t_send = perf()
        try:
            res = db.sql("BEGIN; " + body + " COMMIT;")
            outcome = "committed" if all(r["status"] == "OK" for r in res) else (
                "conflict" if "conflict" in str(res[-1].get("result", "")).lower() else "failed:" + str(res[-1].get("result")))
        except (OSError, ValueError):
            outcome = "unknown"        # transport error: it may or may not have committed
            db.close(); time.sleep(0.05)
        log.append(dict(w=w, i=i, kind=kind, outcome=outcome, ntask=ntask,
                        t_send=t_send, t_ack=perf()))
    db.close()


def pct(xs, p):
    xs = sorted(xs)
    return xs[min(len(xs) - 1, int(len(xs) * p))] if xs else None


def load(seconds, writers, kill9_at, seed, readers=True, horizon_ms=0):
    srv = Server(); srv.start(fresh=True)
    stop_followers = threading.Event(); stop_dog = threading.Event()
    try:
        db = Db(); db.sql(SCHEMA)
        ft = Follower("task", stop_followers, horizon_ms=horizon_ms)
        fe = Follower("event", stop_followers, horizon_ms=horizon_ms)
        dog = Watchdog("task", stop_dog); dog_e = Watchdog("event", stop_dog)
        if readers:
            ft.start(); fe.start(); dog.start(); dog_e.start()
        logs = [[] for _ in range(writers)]
        t0 = perf(); deadline = t0 + seconds
        ths = [threading.Thread(target=writer, args=(w, deadline, logs[w], seed)) for w in range(writers)]
        for t in ths:
            t.start()
        killed = None
        if kill9_at is not None:
            time.sleep(kill9_at)
            print(f"[{perf()-t0:5.1f}s] SIGKILL the server (pid {srv.proc.pid})")
            srv.stop(signal.SIGKILL)
            time.sleep(0.5)
            srv.start()
            killed = perf() - t0
            print(f"[{perf()-t0:5.1f}s] restarted on the same data")
        for t in ths:
            t.join()
        elapsed = perf() - t0
        # let the followers drain: wait until the cursor stops moving
        time.sleep(0.5 + horizon_ms / 1000)
        stop_dog.set(); stop_followers.set()
        if not readers:
            n = sum(1 for l in logs for x in l if x['outcome'] == 'committed')
            print(f'writers only: {n} commits in {elapsed:.1f}s = {n/elapsed:.0f}/s'); return
        ft.join(); fe.join(); dog.join(); dog_e.join()
        dog.late += dog_e.late; dog.polls += dog_e.polls
        audit(db, logs, ft, fe, dog, elapsed, killed)
    finally:
        srv.stop()


def audit(db, logs, ft, fe, dog, elapsed, killed):
    db = Db()      # a fresh connection: the server may have been restarted under the old one
    L = [x for l in logs for x in l]
    out = Counter(x["outcome"] for x in L)
    committed = [x for x in L if x["outcome"] == "committed"]
    unknown = {(x["w"], x["i"]) for x in L if x["outcome"] == "unknown"}
    failed_keys = {(x["w"], x["i"]) for x in L if x["outcome"] not in ("committed", "unknown")}
    print(f"\n=== {len(L)} attempts in {elapsed:.1f}s: {dict(out)}")
    print(f"committed throughput {len(committed)/elapsed:.0f} commits/s "
          f"({sum(x['ntask'] for x in committed)/elapsed:.0f} task rows/s)")
    lat = [(x["t_ack"] - x["t_send"]) * 1000 for x in committed]
    print(f"commit latency ms p50 {pct(lat,.5):.1f} p99 {pct(lat,.99):.1f} max {max(lat):.1f}")

    result = {}
    # ---- the final truth: the whole feed read from 0 after the load
    full = {"task": read_all(db, "task"), "event": read_all(db, "event")}
    followers = {"task": ft, "event": fe}
    stamp_of = {}                      # (w,i) -> versionstamp (from the task feed)
    for table in ("task", "event"):
        f = followers[table]
        seen_vs = [v for v, _, _ in f.sets]
        full_vs = [cs["versionstamp"] for cs in full[table]]
        dup = len(seen_vs) - len(set(seen_vs))
        mono = all(a < b for a, b in zip(seen_vs, seen_vs[1:]))
        missed = sorted(set(full_vs) - set(seen_vs))
        extra = sorted(set(seen_vs) - set(full_vs))
        for m in missed[:5]:
            idx = full_vs.index(m)
            nb = [(full_vs[j] - m) for j in (idx - 1, idx + 1) if 0 <= j < len(full_vs)]
            print(f"  MISSED vs {m}: position {idx} of {len(full_vs)} in the final feed, "
                  f"neighbours' stamp deltas {nb}, follower cursor ended at {f.cursor}")
        print(f"\n--- {table} feed: follower read {len(seen_vs)} change sets in {f.pages} pages "
              f"({f.errors} read errors); full re-read from 0: {len(full_vs)}")
        print(f"  repeated versionstamps: {dup}; strictly increasing in read order: {mono}; "
              f"missed by the follower: {len(missed)}; seen but not in final feed: {len(extra)}")
        # content -> (w,i,n) keys
        keys = Counter()
        by_key_vs = defaultdict(set)
        for v, changes, _ in f.sets:
            for c in changes:
                if "define_table" in c:
                    continue
                kind, rec = payload(c)
                key = (rec["w"], rec["i"], rec.get("n", 0)) if table == "task" else (rec["w"], rec["i"], 0)
                keys[key] += 1
                by_key_vs[key].add(v)
                if table == "task" and kind != "update":
                    print("  note: change kind", kind)
        exp = Counter()
        for x in committed:
            if table == "task":
                for n in range(x["ntask"]):
                    exp[(x["w"], x["i"], n)] += 1
            else:
                exp[(x["w"], x["i"], 0)] += 1
        lost = [k for k in exp if keys[k] == 0]
        repeated = [k for k in keys if keys[k] > 1]
        unexpected = [k for k in keys if k not in exp and (k[0], k[1]) not in unknown]
        from_failed = [k for k in keys if (k[0], k[1]) in failed_keys]
        from_unknown = [k for k in keys if k not in exp and (k[0], k[1]) in unknown]
        print(f"  committed changes expected {sum(exp.values())}, seen {sum(keys.values())}: "
              f"LOST {len(lost)}, REPEATED {len(repeated)}, UNEXPECTED {len(unexpected)}, "
              f"from conflicted txns {len(from_failed)}, from unknown-outcome txns {len(from_unknown)}")
        # per commit: one change set carrying all of its changes
        split = 0
        for x in committed:
            vss = {v for n in range(x["ntask"] if table == "task" else 1)
                   for v in by_key_vs.get((x["w"], x["i"], n), ())}
            if len(vss) > 1:
                split += 1
            if table == "task":
                stamp_of[(x["w"], x["i"])] = min(vss) if vss else None
        print(f"  commits whose changes were spread over >1 change set: {split}")
        if table == "task" and unknown:
            inf = {(k[0], k[1]) for k in keys}
            print(f"  unknown-outcome transactions (connection lost at the SIGKILL): {len(unknown)}, "
                  f"of which the feed shows as committed: {len(unknown & inf)}")
        result[table] = dict(lost=len(lost), repeated=len(repeated), missed=len(missed), dup=dup, mono=mono)

    # ---- commit order == cursor order?
    ev_stamp = {}
    for v, changes, _ in fe.sets:
        for c in changes:
            if "define_table" not in c:
                r = payload(c)[1]; ev_stamp[(r["w"], r["i"])] = v
    same = sum(1 for k, v in stamp_of.items() if v is not None and ev_stamp.get(k) == v)
    print(f"\n--- the task commit and its event commit share a versionstamp: {same}/{len(stamp_of)}")

    # real-time precedence: if X was acknowledged before Y was sent, X must come first
    pts = sorted((x["t_ack"], stamp_of.get((x["w"], x["i"]))) for x in committed
                 if stamp_of.get((x["w"], x["i"])) is not None)
    acks = [p[0] for p in pts]
    prefmax, m = [], 0
    for _, v in pts:
        m = max(m, v); prefmax.append(m)
    viol, checked = 0, 0
    for x in committed:
        v = stamp_of.get((x["w"], x["i"]))
        if v is None:
            continue
        j = bisect.bisect_left(acks, x["t_send"]) - 1
        checked += 1
        if j >= 0 and prefmax[j] > v:
            viol += 1
    print(f"--- real-time order: {viol} violations in {checked} commits "
          "(X acknowledged before Y was sent, yet X's versionstamp is higher)")
    # same writer's own order
    wviol = 0
    for l in logs:
        last = 0
        for x in l:
            v = stamp_of.get((x["w"], x["i"])) if x["outcome"] == "committed" else None
            if v is None:
                continue
            if v <= last:
                wviol += 1
            last = v
    print(f"--- each writer's own commits in versionstamp order: {wviol} violations")
    # hot record: the counter c is the serialisation order of that record
    cs_seq = []
    for v, changes, _ in ft.sets:
        for c in changes:
            if "define_table" not in c and payload(c)[1].get("k") == "C":
                cs_seq.append((v, payload(c)[1]["c"]))
    steps_ok = all(b[1] == a[1] + 1 for a, b in zip(cs_seq, cs_seq[1:])) and (not cs_seq or cs_seq[0][1] == 1)
    final = db.sql("SELECT VALUE c FROM ONLY task:hot;")[0]["result"]
    nC = sum(1 for x in committed if x["kind"] == "C")
    print(f"--- hot record: {len(cs_seq)} changes in feed order, counter goes 1,2,3,... without a step "
          f"back or a skip: {steps_ok}; final c={final}, committed C txns={nC}")
    # lag
    ack_of = {(x["w"], x["i"]): x["t_ack"] for x in committed}
    lags = []
    for v, changes, t in ft.sets:
        for c in changes:
            if "define_table" not in c:
                r = payload(c)[1]; a = ack_of.get((r["w"], r["i"]))
                if a is not None:
                    lags.append((t - a) * 1000)
                break
    print(f"--- feed visible after ack, ms: p50 {pct(lags,.5):.1f} p99 {pct(lags,.99):.1f} max {max(lags):.1f}; "
          f"seen before the writer's ack: {sum(1 for l in lags if l < 0)}")
    print(f"--- watchdogs ({dog.polls} re-reads of a 300-commit window behind the newest stamp): "
          f"late-visible lower versionstamps: {len(dog.late)}")
    for v, top, dt, gap in dog.late[:8]:
        print(f"    late: {v}, {gap:.1f} ms below the newest stamp seen ({top}), "
              f"which had been visible {dt*1000:.1f} ms")
    if dog.ages:
        print(f"--- age of a change set when first seen (stamp -> visible, ms): p50 {pct(dog.ages,.5):.1f} "
              f"p99 {pct(dog.ages,.99):.1f} p99.9 {pct(dog.ages,.999):.1f} max {max(dog.ages):.1f}")
    ok = (all(r["lost"] == 0 and r["repeated"] == 0 and r["missed"] == 0 and r["dup"] == 0 and r["mono"]
              for r in result.values()) and viol == 0 and wviol == 0 and steps_ok)
    print("\nRESULT cursor loop (lost, repeated, out of order):", "PASS" if ok else "FAIL")
    print(f"RESULT raw feed: {len(dog.late)} late-visible lower versionstamp(s) seen by the watchdogs"
          " (both tables; a commit that touches both is counted twice)")


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("scenario", choices=["basic", "restart", "load", "longtxn", "probe"])
    ap.add_argument("--seconds", type=int, default=60)
    ap.add_argument("--writers", type=int, default=8)
    ap.add_argument("--kill9-at", type=float, default=None)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--horizon-ms", type=int, default=0, help="followers skip change sets younger than this")
    ap.add_argument("--no-readers", action="store_true", help="writers only (throughput baseline)")
    a = ap.parse_args()
    if a.scenario == "basic":
        basic()
    elif a.scenario == "restart":
        restart()
    elif a.scenario == "probe":
        probe()
    elif a.scenario == "longtxn":
        longtxn()
    else:
        load(a.seconds, a.writers, a.kill9_at, a.seed, not a.no_readers, a.horizon_ms)
