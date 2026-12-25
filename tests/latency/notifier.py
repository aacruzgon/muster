#!/usr/bin/env python3
"""P0.4's load test for the notifier (R4's follow-up, issue #183), on the server host.

Standard library only; run as `python3 -I`. It reuses `latency.py`'s HTTP connection, its
load and CI monitor and its cgroup memory sampler, loaded from beside this file. Subcommands:

  up      make a scratch stack in --dir and start it: SurrealDB 4.0.1 as the deployment's unit
          starts it (the wrapper, the capability flags, `sync=every`, the 128 MiB cache and
          64 MiB memtable) and `musterd`, each in a transient user unit with the deployment's
          `MemoryMax=` (1536M and 368M); the users, the migrations, a machine token, and two
          `muster` webhooks pointing at this tool's stubs, `fast` and `hang`. `--faketime`
          runs both under libfaketime, with an offset read from a file that `clock` changes.
  start   start a stopped stack again, with its data
  down    stop both units (only the two this stack names)
  run     the lag run: writers and watchers (N4's 20 agents by default), the webhook stubs, a
          reader of `GET /v1/stream`, every notice's arrival in its inbox by long poll, then
          an audit of every notice against the change feed and the comparison with
          `muster_notifier_lag_seconds`
  clock   the same load on a stack started with --faketime +OFFSET: the clock steps back by
          OFFSET, then SurrealDB (and `musterd`) restart on the clock that is behind, with
          claims live; writes must be refused until the clock passes the newest stamp, and
          the audit must find every notice once
  report  print the summaries a run wrote

The audit (both `run` and `clock`): the change feed is read again from the run's start
through the stream (`Last-Event-ID`), and every event the run's agents made gives the
notices the notifier must write (docs/notices.md, "Notice kinds"); every inbox is read again
from 0. Missing, invented and repeated notices are counted; each must be 0.

See docs/testing.md, "The notifier under load", and its record in docs/spikes/.
"""

import argparse
import hashlib
import hmac
import http.client
import http.server
import importlib.util
import json
import os
import random
import secrets
import socket
import subprocess
import sys
import threading
import time
import urllib.parse
from collections import Counter, defaultdict
from datetime import datetime, timezone

_here = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location("latency", os.path.join(_here, "latency.py"))
L = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(L)

REPO = os.path.dirname(os.path.dirname(_here))
KINDS = ["ready", "blocked", "closed", "expired", "claimed"]
# The notifier's lag histogram's buckets (docs/operations.md, "Quiet failures").
BUCKETS = [1, 2.5, 5, 7.5, 10, 15, 20, 30, 60, 120, 300]
# Each writer's cycle on a task of its own: the verbs its writes record.
CYCLE = [("create", "created"), ("claim", "claimed"), ("note", "note_added"),
         ("block", "blocked"), ("unblock", "unblocked"), ("claim", "claimed"),
         ("close", "closed")]
MACHINE = "pc"


# ---- The stack --------------------------------------------------------------------------


class Stack:
    """A scratch SurrealDB and `musterd` in --dir, each in a transient user unit."""

    def __init__(self, args):
        self.dir = os.path.abspath(os.path.expanduser(args.dir))
        meta = os.path.join(self.dir, "stack.json")
        if os.path.exists(meta):
            with open(meta) as f:
                self.m = json.load(f)
        else:
            self.m = {}

    def path(self, *p):
        return os.path.join(self.dir, *p)

    def save(self):
        with open(self.path("stack.json"), "w") as f:
            json.dump(self.m, f, indent=1)

    @property
    def server(self):
        return f"http://127.0.0.1:{self.m['port']}"

    def token(self):
        return L.read_token(self.path("cfg", "pc.token"))

    def cgroup(self, unit):
        out = subprocess.run(["systemctl", "--user", "show", "-p", "ControlGroup", "--value", unit],
                             capture_output=True, text=True).stdout.strip()
        return f"/sys/fs/cgroup{out}" if out else None

    def faketime_env(self):
        if not self.m.get("faketime"):
            return []
        return [f"--setenv=LD_PRELOAD={self.m['faketime_lib']}",
                f"--setenv=FAKETIME_TIMESTAMP_FILE={self.path('faketime')}",
                "--setenv=FAKETIME_CACHE_DURATION=1",
                "--setenv=FAKETIME_DONT_FAKE_MONOTONIC=1"]

    def start_surreal(self):
        m = self.m
        data = (f"surrealkv://{self.path('data', 'surreal')}?sync=every"
                "&block_cache_capacity=134217728&max_memtable_size=67108864")
        cmd = ["systemd-run", "--user", "--quiet", "--collect", f"--unit={m['unit']}-surreal",
               f"-p", f"MemoryMax={m['surreal_max']}", "-p", "TimeoutStopSec=30s",
               "-p", f"LoadCredential=root.pass:{self.path('cfg', 'root.pass')}",
               *self.faketime_env(), "--",
               os.path.join(m["src"], "deploy", "systemd", "muster-surreal-start"), m["surreal"],
               "start", "--bind", f"127.0.0.1:{m['surreal_port']}", "--no-defaults", "--log", "warn",
               "--deny-net", "--deny-scripting", "--deny-arbitrary-query=guest,record",
               "--deny-http=mcp,graphql,gql,key,signup,api,bucket", data]
        subprocess.run(cmd, check=True)
        wait_http(f"http://127.0.0.1:{m['surreal_port']}/health", 60)

    def start_musterd(self):
        m = self.m
        cmd = ["systemd-run", "--user", "--quiet", "--collect", f"--unit={m['unit']}-musterd",
               "-p", f"MemoryMax={m['musterd_max']}",
               "-p", f"LoadCredential=musterd.pass:{self.path('cfg', 'musterd.pass')}",
               f"--setenv=HOME={self.path('home')}", f"--setenv=XDG_RUNTIME_DIR={self.path('run')}",
               "--setenv=RUST_LOG=info", "--setenv=MALLOC_ARENA_MAX=2",  # as deploy/systemd/musterd.service
               *self.faketime_env(), "--",
               m["musterd"], "--config", self.path("cfg", "musterd.toml"), "serve"]
        subprocess.run(cmd, check=True)

    def wait_ready(self, timeout=120):
        return wait_http(self.server + "/readyz", timeout)

    def stop(self, which, kill=False):
        unit = f"{self.m['unit']}-{which}"
        if kill:
            subprocess.run(["systemctl", "--user", "kill", "--signal=SIGKILL", unit],
                           capture_output=True)
            time.sleep(0.5)
        subprocess.run(["systemctl", "--user", "stop", unit], capture_output=True)
        for _ in range(60):
            r = subprocess.run(["systemctl", "--user", "is-active", unit], capture_output=True, text=True)
            if r.stdout.strip() not in ("active", "deactivating", "activating"):
                return
            time.sleep(0.5)

    def set_offset(self, seconds):
        with open(self.path("faketime"), "w") as f:
            f.write(f"{int(seconds):+d}\n")


def wait_http(url, timeout):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            u = urllib.parse.urlsplit(url)
            c = http.client.HTTPConnection(u.hostname, u.port, timeout=2)
            c.request("GET", u.path)
            if c.getresponse().status == 200:
                return True
        except OSError:
            pass
        time.sleep(0.25)
    return False


def sql(port, password, text):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    auth = "Basic " + __import__("base64").b64encode(f"root:{password}".encode()).decode()
    c.request("POST", "/sql", body=text.encode(),
              headers={"Accept": "application/json", "Authorization": auth})
    r = c.getresponse()
    body = r.read().decode()
    if r.status != 200 or '"ERR"' in body:
        raise SystemExit(f"/sql answered {r.status}: {body[:500]}")


def cmd_up(args):
    st = Stack(args)
    if st.m:
        raise SystemExit(f"{st.dir} already holds a stack; `down` it, or give another --dir")
    for port in (args.surreal_port, args.port, args.stub_port):
        if port in (7070, 8000) or 23000 <= port <= 24499:
            raise SystemExit(f"port {port} is the deployment's or the tests' block")
        with socket.socket() as s:
            if s.connect_ex(("127.0.0.1", port)) == 0:
                raise SystemExit(f"port {port} is in use")
    old = os.umask(0o077)
    for d in ("data", "cfg", "state", "run", "home"):
        os.makedirs(st.path(d), exist_ok=True)
    pw = {n: secrets.token_hex(24) for n in ("root", "musterd", "admin", "backup")}
    for n, v in pw.items():
        with open(st.path("cfg", f"{n}.pass"), "w") as f:
            f.write(v)
    token = secrets.token_hex(32)
    with open(st.path("cfg", "pc.token"), "w") as f:
        f.write(token)
    with open(st.path("state", "machine-tokens.toml"), "w") as f:
        f.write(f'[machines]\n{MACHINE} = "{hashlib.sha256(token.encode()).hexdigest()}"\n')
    secret = secrets.token_hex(32)
    with open(st.path("cfg", "webhook.secret"), "w") as f:
        f.write(secret)
    os.umask(old)
    st.m = {
        "unit": args.unit, "src": os.path.abspath(args.src), "surreal": args.surreal,
        "musterd": os.path.abspath(args.musterd), "surreal_port": args.surreal_port,
        "port": args.port, "stub_port": args.stub_port, "surreal_max": args.surreal_max,
        "musterd_max": args.musterd_max, "faketime": args.faketime is not None,
        "faketime_lib": os.path.abspath(args.faketime_lib) if args.faketime_lib else None,
    }
    if args.faketime is not None:
        if not args.faketime_lib:
            raise SystemExit("--faketime needs --faketime-lib (libfaketimeMT.so.1)")
        st.set_offset(args.faketime)
    st.save()
    st.start_surreal()
    sql(args.surreal_port, pw["root"],
        "DEFINE NAMESPACE IF NOT EXISTS muster; USE NS muster; "
        "DEFINE DATABASE IF NOT EXISTS main STRICT; USE DB main; "
        f"DEFINE USER OVERWRITE musterd ON DATABASE PASSWORD '{pw['musterd']}' ROLES EDITOR "
        "DURATION FOR TOKEN 1h, FOR SESSION NONE; "
        f"DEFINE USER OVERWRITE muster_admin ON DATABASE PASSWORD '{pw['admin']}' ROLES OWNER "
        "DURATION FOR TOKEN 1h, FOR SESSION NONE; "
        f"DEFINE USER OVERWRITE muster_backup ON DATABASE PASSWORD '{pw['backup']}' ROLES VIEWER "
        "DURATION FOR TOKEN 1h, FOR SESSION NONE;")
    stub = f"http://127.0.0.1:{args.stub_port}"
    with open(st.path("cfg", "musterd.toml"), "w") as f:
        f.write(f'peer_check = "local"\nbind = "127.0.0.1:{args.port}"\n'
                f'machine_tokens = "{st.path("state", "machine-tokens.toml")}"\n'
                f'database_url = "ws://127.0.0.1:{args.surreal_port}"\ndatabase_user = "musterd"\n'
                f'notifier_cursor = "{st.path("state", "notifier-cursor")}"\n\n'
                f'[health]\nsurreal_cgroup = "{st.cgroup(args.unit + "-surreal")}"\n\n'
                f'[push.webhook.fast]\nurl = "{stub}/fast"\nsecret = "{secret}"\n\n'
                f'[push.webhook.hang]\nurl = "{stub}/hang"\nsecret = "{secret}"\n')
    # A direct admin command refuses while any `musterd` holds an admin socket in one of its
    # candidate runtime directories, `/run/user/<uid>` among them, where the deployment's
    # keeps its own. So the scratch migrate runs in a unit that sees an empty tmpfs there.
    subprocess.run(["systemd-run", "--user", "--quiet", "--collect", "--wait", "--pipe",
                    f"--unit={args.unit}-migrate", "-p", f"TemporaryFileSystem=/run/user/{os.getuid()}",
                    f"--setenv=HOME={st.path('home')}", f"--setenv=XDG_RUNTIME_DIR={st.path('run')}",
                    f"--setenv=MUSTER_SURREAL_BIN={args.surreal}", "--",
                    st.m["musterd"], "--config", st.path("cfg", "musterd.toml"), "admin", "migrate"],
                   check=True)
    st.start_musterd()
    if not st.wait_ready():
        raise SystemExit("musterd isn't ready after 120 s: journalctl --user -u "
                         f"{args.unit}-musterd")
    print(json.dumps({"server": st.server, "token": st.path("cfg", "pc.token"),
                      "machine": MACHINE, "surreal": st.cgroup(args.unit + "-surreal"),
                      "musterd": st.cgroup(args.unit + "-musterd")}))


def cmd_start(args):
    st = Stack(args)
    if not st.m:
        raise SystemExit(f"no stack in {st.dir}")
    st.start_surreal()
    st.start_musterd()
    if not st.wait_ready():
        raise SystemExit("musterd isn't ready after 120 s")
    print(f"started {st.m['unit']}-surreal and {st.m['unit']}-musterd on {st.server}")


def cmd_down(args):
    st = Stack(args)
    if not st.m:
        raise SystemExit(f"no stack in {st.dir}")
    st.stop("musterd")
    st.stop("surreal")
    print(f"stopped {st.m['unit']}-musterd and {st.m['unit']}-surreal; the data is in {st.dir}")


# ---- HTTP -------------------------------------------------------------------------------


class Client:
    """One agent's calls: the machine token, `Muster-Agent`, a new connection per request,
    and an idempotency key that a retry of the same write reuses."""

    def __init__(self, server, token, agent, timeout=10.0):
        u = urllib.parse.urlsplit(server)
        self.host, self.port, self.token, self.agent, self.timeout = u.hostname, u.port, token, agent, timeout

    def call(self, method, path, body=None, query=None, key=None, timeout=None, prefix="/v1"):
        url = prefix + path + ("?" + urllib.parse.urlencode(query) if query else "")
        headers = {"Authorization": f"Bearer {self.token}", "Accept": "application/json",
                   "Muster-Agent": self.agent, "Muster-CLI-Version": L.CLI_VERSION}
        data = None
        if method != "GET":
            headers["Idempotency-Key"] = f'"{key or secrets.token_hex(16)}"'
            data = json.dumps(body if body is not None else {}).encode()
            headers["Content-Type"] = "application/json"
        c = L.OneWriteConnection(self.host, self.port, timeout=timeout or self.timeout)
        try:
            c.request(method, url, body=data, headers=headers)
            r = c.getresponse()
            raw = r.read()
        finally:
            c.close()
        try:
            parsed = json.loads(raw) if raw else None
        except ValueError:
            parsed = raw.decode(errors="replace")
        return r.status, parsed

    def write(self, method, path, body=None, log=None, op=None, stop=None, give_up=600):
        """A write retried with the same key while the answer is Busy (5), unreachable (6) or
        a dropped connection, as the CLI does; every attempt is logged. Returns (code, body)."""
        key = secrets.token_hex(16)
        first = time.time()
        while True:
            t0 = time.time()
            try:
                status, b = self.call(method, path, body, key=key)
                code = L.exit_code_of(status, b)
            except OSError as e:
                status, b, code = None, str(e), 6
            t1 = time.time()
            if log is not None:
                log.append({"agent": self.agent, "op": op, "path": path, "sent": t0, "answered": t1,
                            "status": status, "code": code})
            if code not in (5, 6) or (stop is not None and stop.is_set()) or t1 - first > give_up:
                return code, b
            time.sleep(0.5 if code == 5 else 1.0)


def parse_ts(text):
    """RFC 3339 with up to nanoseconds, as jiff writes it, to Unix seconds."""
    main, _, frac = text.rstrip("Z").partition(".")
    t = datetime.fromisoformat(main).replace(tzinfo=timezone.utc).timestamp()
    return t + (float("0." + frac) if frac else 0.0)


def stamp_seconds(cursor):
    """A stream cursor's versionstamp (`<stamp>.<index>`) as Unix seconds, and the stamp."""
    stamp = int(cursor.split(".")[0])
    return (stamp >> 16) / 1000.0, stamp


# ---- The stubs --------------------------------------------------------------------------


class Stubs:
    """`/fast` answers 200 at once and records each batch; `/hang` holds the request for
    `hang` seconds, past `musterd`'s 10-second push timeout. Both check the signature."""

    def __init__(self, port, secret, hang=30.0):
        self.batches, self.bad_signatures, self.lock = [], 0, threading.Lock()
        outer = self

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def do_POST(self):
                t = time.time()
                body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
                want = "sha256=" + hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
                ok = hmac.compare_digest(want, self.headers.get("Muster-Signature", ""))
                try:
                    batch = json.loads(body)
                except ValueError:
                    batch = {}
                with outer.lock:
                    if not ok:
                        outer.bad_signatures += 1
                    outer.batches.append({"t": t, "path": self.path, "agent": batch.get("agent"),
                                          "notices": [(n["number"], n["kind"], n.get("event"))
                                                      for n in batch.get("notices", [])]})
                if self.path == "/hang":
                    time.sleep(hang)
                try:
                    self.send_response(200)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                except OSError:
                    pass

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", port), H)
        self.httpd.daemon_threads = True
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def close(self):
        self.httpd.shutdown()


# ---- Readers ----------------------------------------------------------------------------


class StreamReader:
    """`GET /v1/stream`: each change set's stamp, the time it was first seen, and the events
    in it. `late` records each change set seen below a stamp already seen, and by how much
    (P0.4's watchdog). With `resume`, it reads from that cursor and stops once idle.

    A reader that starts at the clock still reaches back one overlap on its second read, so
    commits made just before it started would look late; `late` and `started` leave out every
    change set stamped before the reader started. A broken connection resumes from the last
    item's cursor, never from the clock again."""

    def __init__(self, client, resume=None, idle=None):
        self.client, self.resume, self.idle = client, resume, idle
        self.started = time.time()
        self.events, self.sets, self.late, self.errors = {}, {}, [], []
        self.newest, self.stop = 0, threading.Event()
        self.cursor = resume
        self.last_item = time.time()
        self.thread = threading.Thread(target=self._run, daemon=True)

    def start(self):
        self.thread.start()
        return self

    def _run(self):
        while not self.stop.is_set():
            try:
                self._follow()
            except (OSError, http.client.HTTPException) as e:
                self.errors.append((time.time(), str(e)))
                time.sleep(1)
            if self.idle and time.time() - self.last_item > self.idle:
                return

    def _follow(self):
        c = http.client.HTTPConnection(self.client.host, self.client.port,
                                       timeout=self.idle or 20)
        h = {"Authorization": f"Bearer {self.client.token}", "Accept": "text/event-stream",
             "Muster-Agent": self.client.agent, "Muster-CLI-Version": L.CLI_VERSION}
        if self.cursor:
            h["Last-Event-ID"] = self.cursor
        c.request("GET", "/v1/stream", headers=h)
        r = c.getresponse()
        if r.status != 200:
            raise OSError(f"stream answered {r.status}: {r.read()[:200]!r}")
        data, eid = [], None
        try:
            while not self.stop.is_set():
                line = r.fp.readline()
                if not line:
                    raise OSError("stream closed")
                line = line.decode().rstrip("\r\n")
                if line.startswith("id:"):
                    eid = line[3:].strip()
                elif line.startswith("data:"):
                    data.append(line[5:].lstrip())
                elif line == "" and data:
                    self._item(json.loads("\n".join(data)), time.time())
                    # Kept on the reader, so a connection that breaks resumes from here.
                    self.cursor, data = eid or self.cursor, []
                if self.idle and time.time() - self.last_item > self.idle:
                    return
        except socket.timeout:
            if self.idle:
                return
            raise OSError("stream read timed out")
        finally:
            c.close()

    def _item(self, item, t):
        self.last_item = t
        secs, stamp = stamp_seconds(item["cursor"])
        if stamp not in self.sets:
            self.sets[stamp] = t
            if stamp < self.newest and secs >= self.started:
                self.late.append({"stamp": stamp, "below_ms": ((self.newest - stamp) >> 16), "t": t})
            self.newest = max(self.newest, stamp)
        e = item["entry"]
        if e["id"] not in self.events:
            actor = e.get("actor") or {}
            self.events[e["id"]] = {"stamp": stamp, "stamp_s": secs, "seen": t, "verb": e["verb"],
                                    "task": e.get("task"), "actor": actor.get("agent"),
                                    "before": e.get("before"), "after": e.get("after")}


class InboxReader:
    """One agent's inbox by long poll: when each notice was first seen."""

    def __init__(self, client, wait="10s"):
        self.client, self.wait = client, wait
        self.seen, self.after, self.errors = {}, 0, 0
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)

    def start(self):
        self.thread.start()
        return self

    def _run(self):
        while not self.stop.is_set():
            try:
                st, b = self.client.call("GET", "/inbox", query={"after": self.after, "wait": self.wait},
                                         timeout=30)
            except OSError:
                self.errors += 1
                time.sleep(1)
                continue
            t = time.time()
            if st != 200 or not isinstance(b, dict):
                self.errors += 1
                time.sleep(1)
                continue
            for n in b["notices"]:
                self.seen.setdefault(n["number"], t)
                self.after = max(self.after, n["number"])


def read_inbox(client):
    """The agent's whole inbox, from 0."""
    out, after = [], 0
    while True:
        st, b = client.call("GET", "/inbox", query={"after": after}, timeout=30)
        if st != 200:
            raise SystemExit(f"inbox of {client.agent}: {st} {b}")
        out += b["notices"]
        if not b["notices"] or not b.get("more"):
            return out
        after = b["notices"][-1]["number"]


def scrape(client):
    """`/metrics`' notifier lag histogram and push outcomes."""
    st, text = client.call("GET", "/metrics", prefix="")
    if st != 200 or not isinstance(text, str):
        return None
    out = {"buckets": {}, "count": 0, "sum": 0.0, "pushes": {}}
    for line in text.splitlines():
        if line.startswith("muster_notifier_lag_seconds_bucket"):
            le = line.split('le="')[1].split('"')[0]
            out["buckets"][le] = float(line.rsplit(" ", 1)[1])
        elif line.startswith("muster_notifier_lag_seconds_count"):
            out["count"] = float(line.rsplit(" ", 1)[1])
        elif line.startswith("muster_notifier_lag_seconds_sum"):
            out["sum"] = float(line.rsplit(" ", 1)[1])
        elif line.startswith("muster_pushes_total{"):
            out["pushes"][line.split("{")[1].split("}")[0]] = float(line.rsplit(" ", 1)[1])
    return out


# ---- The host -------------------------------------------------------------------------


class Host:
    """The server host while a run goes, every 10 s: load average, `MemAvailable` and swap in
    use, and every 60 s the CI jobs in progress on `--ci-repo`s (`gh run list`, when `gh`
    can). It trips, stopping the run, if `MemAvailable` falls under `--min-available` or swap
    in use grows by more than `--max-swap-growth` from the run's start: the deployment's own
    server, on the same host, comes first."""

    def __init__(self, args, stop):
        self.args, self.stop_run = args, stop
        self.samples, self.jobs, self.tripped = [], set(), None
        self.stop = threading.Event()
        self.swap0 = None
        self.thread = threading.Thread(target=self._run, daemon=True)

    @staticmethod
    def meminfo():
        m = {}
        with open("/proc/meminfo") as f:
            for line in f:
                k, v = line.split(":", 1)
                m[k] = int(v.split()[0]) * 1024
        return m

    def probe(self):
        m = self.meminfo()
        with open("/proc/loadavg") as f:
            load = float(f.read().split()[0])
        s = {"t": time.time(), "load": load, "available_mib": m["MemAvailable"] >> 20,
             "swap_used_mib": (m["SwapTotal"] - m["SwapFree"]) >> 20}
        self.samples.append(s)
        if self.swap0 is None:
            self.swap0 = s["swap_used_mib"]
        if s["available_mib"] < self.args.min_available:
            self.trip(f"MemAvailable {s['available_mib']} MiB < {self.args.min_available} MiB")
        elif s["swap_used_mib"] - self.swap0 > self.args.max_swap_growth:
            self.trip(f"swap in use grew {s['swap_used_mib'] - self.swap0} MiB")

    def trip(self, why):
        if not self.tripped:
            self.tripped = why
            print(f"PAUSED: {why}; stopping the run", file=sys.stderr)
            self.stop_run.set()

    def ci(self):
        for repo in self.args.ci_repo:
            try:
                out = subprocess.run(["gh", "run", "list", "-R", repo, "--status", "in_progress",
                                      "--json", "workflowName,displayTitle,headBranch"],
                                     capture_output=True, text=True, timeout=30).stdout
                for r in json.loads(out or "[]"):
                    self.jobs.add(f"{repo.split('/')[-1]}: {r['workflowName']} ({r['headBranch']})")
            except (OSError, ValueError, subprocess.SubprocessError):
                pass

    def _run(self):
        n = 0
        while not self.stop.wait(10):
            self.probe()
            n += 1
            if n % 6 == 0:
                self.ci()

    def __enter__(self):
        self.probe()
        self.ci()
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.stop.set()
        self.thread.join()
        self.probe()
        self.ci()

    def summary(self):
        def span(k):
            v = [x[k] for x in self.samples]
            return [min(v), max(v)] if v else None
        return {"load": span("load"), "available_mib": span("available_mib"),
                "swap_used_mib": span("swap_used_mib"), "ci_jobs": sorted(self.jobs),
                "paused": self.tripped}


# ---- The load ---------------------------------------------------------------------------


class Load:
    """Writers each cycling tasks of their own (CYCLE), each holding `held` claims for the
    whole run on which the other writers leave notes (holder notices with claims live);
    watchers subscribed to every project's notices, reading their inboxes by long poll, a
    share of them pushed to the `fast` webhook and, with `hang`, one to `hang`."""

    def __init__(self, args, server, token, projects, run_id):
        self.args, self.server, self.token, self.run_id = args, server, token, run_id
        self.projects = projects
        self.writers = [f"{MACHINE}:{run_id}-w{i:02d}" for i in range(args.writers)]
        self.watchers = [f"{MACHINE}:{run_id}-o{i:02d}" for i in range(args.watchers)]
        self.push = {}
        for i, w in enumerate(self.watchers):
            if args.hang and i == 0:
                self.push[w] = "hang"
            elif i % 2 == 1 or args.watchers == 1:
                self.push[w] = "fast"
        self.log, self.held, self.tokens, self.current = [], {}, {}, {}
        self.stop = threading.Event()
        self.rng = random.Random(args.seed)
        self.renew_failures = []
        self.subscribed_at = 0.0

    def client(self, agent):
        return Client(self.server, self.token, agent)

    def setup(self):
        for w in self.watchers:
            c = self.client(w)
            code, b = c.write("POST", "/subscriptions", {"project": None, "notices": KINDS})
            if code:
                raise SystemExit(f"subscribe {w}: {code} {b}")
            if w in self.push:
                code, b = c.write("POST", "/push", {"target": f"webhook:{self.push[w]}"})
                if code:
                    raise SystemExit(f"push {w}: {code} {b}")
        self.subscribed_at = time.time()
        for i, w in enumerate(self.writers):
            c, p = self.client(w), self.projects[i % len(self.projects)]
            for _ in range(self.args.held):
                code, t = c.write("POST", "/tasks", {"project": p, "title": f"held by {w}"},
                                  self.log, "create")
                if code:
                    raise SystemExit(f"create {w}: {code} {t}")
                code, cl = c.write("POST", f"/tasks/{t['id']}/claim", {}, self.log, "claim")
                if code:
                    raise SystemExit(f"claim {t['id']}: {code} {cl}")
                self.held[t["id"]] = w
                self.tokens[t["id"]] = cl["token"]

    def renewer(self):
        while not self.stop.wait(self.args.renew_every):
            for tid, w in list(self.held.items()):
                code, b = self.client(w).write("POST", f"/tasks/{tid}/renew",
                                               {"token": self.tokens[tid]}, self.log, "renew",
                                               self.stop)
                if code:
                    self.renew_failures.append((time.time(), tid, code))

    def writer(self, i, gate):
        w = self.writers[i]
        c, p = self.client(w), self.projects[i % len(self.projects)]
        rng = random.Random(self.args.seed * 1000 + i)
        others = [t for t, h in self.held.items() if h != w]
        mean = len(self.writers) / self.args.rate
        task, token, step = None, None, 0
        while not self.stop.is_set():
            if self.stop.wait(rng.expovariate(1.0 / mean)):
                return
            gate.wait()
            op, _ = CYCLE[step]
            if op == "create":
                code, b = c.write("POST", "/tasks", {"project": p, "title": L.text(rng, 5)},
                                  self.log, op, self.stop)
                task = b["id"] if code == 0 else None
            elif op == "claim":
                code, b = c.write("POST", f"/tasks/{task}/claim", {}, self.log, op, self.stop)
                token = b["token"] if code == 0 else None
                if token:
                    self.current[w] = (task, token)
            elif op == "note":
                target = rng.choice(others)
                code, b = c.write("POST", f"/tasks/{target}/notes",
                                  {"kind": "progress", "body": L.text(rng, 8)}, self.log, op, self.stop)
            elif op == "block":
                code, b = c.write("POST", f"/tasks/{task}/block",
                                  {"on": "external", "reason": "load", "token": token},
                                  self.log, op, self.stop)
            elif op == "unblock":
                code, b = c.write("POST", f"/tasks/{task}/unblock", None, self.log, op, self.stop)
            else:
                code, b = c.write("POST", f"/tasks/{task}/close",
                                  {"outcome": "done", "token": token, "report": "load"},
                                  self.log, op, self.stop)
            if code == 0:
                if op in ("block", "close"):
                    self.current.pop(w, None)
                step = (step + 1) % len(CYCLE)
            elif not self.stop.is_set():
                self.log.append({"agent": w, "op": op, "error": code, "body": str(b)[:300],
                                 "t": time.time()})
                step, task = 0, None  # start a new task rather than guess its state

    def teardown(self):
        for w in self.watchers:
            c = self.client(w)
            c.write("DELETE", "/subscriptions")
            if w in self.push:
                c.write("DELETE", "/push")
        for tid, w in self.held.items():
            self.client(w).write("POST", f"/tasks/{tid}/close",
                                 {"outcome": "done", "token": self.tokens[tid], "report": "end of run"})
        # A cycle stopped between claim and block or close: release it, so its lease doesn't
        # expire into the next run's inboxes.
        for w, (tid, token) in self.current.items():
            self.client(w).write("POST", f"/tasks/{tid}/release", {"token": token})


# ---- The audit --------------------------------------------------------------------------


def expected_notices(events, load):
    """What the run's events must give (docs/notices.md, "Notice kinds";
    `muster_core::event_notices`): `want`, the notices that must be there, (recipient, kind,
    event id), and `ready`, for each create or unblock, the `ready` notice of every watcher.

    A `ready` is worked out from the task as the notifier reads it, not as the commit left it
    (`ready_task` in `crates/musterd/src/notifier.rs`), so a task claimed or blocked again
    before the notifier read its create gets none, by design: `muster ready` is the source
    of truth. The audit allows that only when the task's next event follows within
    `--ready-grace` seconds, and never for some watchers and not others. An `expired` goes
    to every watcher whoever ended the lease; other events of other agents are left out."""
    ours = set(load.writers) | set(load.watchers)
    want, ready = set(), {}
    for eid, e in events.items():
        if e["verb"] == "expired":
            # The reaper ends a lease (no agent is the actor): a claim an earlier run left,
            # or one of this run's that lapsed. Every watcher hears of it.
            for w in load.watchers:
                want.add((w, "expired", eid))
            continue
        if e["actor"] not in ours:
            continue
        kind = {"claimed": "claimed", "blocked": "blocked", "closed": "closed"}.get(e["verb"])
        if kind:
            for w in load.watchers:
                want.add((w, kind, eid))
        if e["verb"] in ("created", "unblocked", "reopened"):
            ready[eid] = {(w, "ready", eid) for w in load.watchers}
        if e["verb"] == "note_added":
            holder = load.held.get(e["task"])
            if holder and holder != e["actor"]:
                want.add((holder, "note_added", eid))
    return want, ready


def split_by_time(want, ready, events, since):
    """Notices of events stamped before `since` (the watchers' subscriptions) may or may not
    be written, as the notifier reads subscriptions when it handles a change set: they are
    neither required nor invented. Returns (required, ready groups to judge, optional)."""
    early = {eid for eid, e in events.items() if e["stamp_s"] < since}
    optional = {k for k in want if k[2] in early}
    for eid in early & set(ready):
        optional |= ready[eid]
    return want - optional, {k: v for k, v in ready.items() if k not in early}, optional


def judge_ready(ready, have, events, grace):
    """Each `ready` group is whole or absent; an absent one is allowed when the task's next
    event came within `grace` seconds. Returns (sent, allowed absent, missing, partial)."""
    after = defaultdict(list)
    for e in events.values():
        after[e["task"]].append(e["stamp_s"])
    for v in after.values():
        v.sort()
    sent, absent_ok, missing, partial = 0, 0, [], []
    for eid, group in ready.items():
        got = group & have
        if got == group:
            sent += 1
            continue
        if got:
            partial.append(eid)
            continue
        e = events[eid]
        nxt = [t for t in after[e["task"]] if t > e["stamp_s"]]
        if nxt and nxt[0] - e["stamp_s"] <= grace:
            absent_ok += 1
        else:
            missing.append(eid)
    return sent, absent_ok, missing, partial


def stats(values):
    v = sorted(values)
    s = L.stats_ms(v) if v else {"n": 0}
    return {k: (round(x / 1000, 3) if k != "n" else x) for k, x in s.items()}  # seconds


def bucket_counts(values):
    out = {str(b): sum(1 for x in values if x <= b) for b in BUCKETS}
    out["+Inf"] = len(values)
    return out


def bucket_quantile(buckets, q):
    """The upper bound of the bucket holding quantile q, from cumulative counts."""
    by = {(float("inf") if k == "+Inf" else float(k)): v for k, v in buckets.items()}
    total = by.get(float("inf"), 0)
    if not total:
        return None
    for b in BUCKETS:
        if by.get(float(b), 0) >= q * total:
            return b
    return "+Inf"


def audit(load, client, live, start_stamp, stubs, metrics_before, metrics_after, grace):
    # The feed again, from the run's start: what the notifier had to deliver.
    resume = f"{start_stamp}.0"
    again = StreamReader(client, resume=resume, idle=12).start()
    again.thread.join(timeout=900)
    again.stop.set()
    events = {k: v for k, v in again.events.items() if v["stamp"] >= start_stamp}
    live_events = {k: v for k, v in live.events.items() if v["stamp"] >= start_stamp}
    missed_by_live = sorted(set(events) - set(live_events))
    for k, v in live_events.items():
        events.setdefault(k, v)
    for k, v in events.items():  # the live stream's sight time, where it had one
        if k in live_events:
            v["seen"] = live_events[k]["seen"]
        else:
            v["seen"] = None

    want, ready = expected_notices(events, load)
    want, ready, optional = split_by_time(want, ready, events, load.subscribed_at)
    agents = load.writers + load.watchers
    got = []
    for a in agents:
        for n in read_inbox(Client(client_server(client), client.token, a)):
            got.append(n)
    keys = Counter((n["agent"], n["kind"], n.get("event")) for n in got if n.get("event") in events)
    # A repeat is never right, whatever its event: count it over every notice from an event,
    # those of events before the run's feed window too.
    every = Counter((n["agent"], n["kind"], n["event"]) for n in got if n.get("event"))
    dups = {k: c for k, c in every.items() if c > 1}
    have = set(keys)
    missing = sorted(want - have)
    allowed = want.union(optional, *ready.values())
    extra = sorted(have - allowed)
    r_sent, r_absent, r_missing, r_partial = judge_ready(ready, have, events, grace)
    other = [n for n in got if n.get("event") not in events]

    # Writes answered 0 against the feed: each must have its event.
    acked = Counter()
    verbs = Counter((e["actor"], e["verb"]) for e in events.values())
    op_verb = {"create": "created", "claim": "claimed", "note": "note_added", "block": "blocked",
               "unblock": "unblocked", "close": "closed"}
    for x in load.log:
        if x.get("code") == 0 and x.get("op") in op_verb:
            acked[(x["agent"], op_verb[x["op"]])] += 1
    lost_writes = {f"{a} {v}": n - verbs.get((a, v), 0) for (a, v), n in acked.items()
                   if verbs.get((a, v), 0) < n}

    # Lags.
    seen_at = {}
    for a, r in readers_of(load).items():
        for num, t in r.seen.items():
            seen_at[(a, num)] = t
    inbox_row, inbox_seen, feed_visible, push_fast, push_hang = [], [], [], [], []
    for n in got:
        e = events.get(n.get("event"))
        if not e:
            continue
        inbox_row.append(parse_ts(n["created_at"]) - e["stamp_s"])
        t = seen_at.get((n["agent"], n["number"]))
        if t:
            inbox_seen.append(t - e["stamp_s"])
    by_stamp = {}
    for e in events.values():
        by_stamp.setdefault(e["stamp"], e)
    for stamp, e in by_stamp.items():
        if e["seen"] and e["stamp_s"] >= live.started:
            feed_visible.append(e["seen"] - e["stamp_s"])
    pushed = Counter()
    for b in stubs.batches:
        for num, kind, ev in b["notices"]:
            e = events.get(ev)
            pushed[(b["agent"], num)] += 1
            if e:
                (push_fast if b["path"] == "/fast" else push_hang).append(b["t"] - e["stamp_s"])
    push_repeats = sum(c - 1 for c in pushed.values() if c > 1)
    owed = [n for n in got if load.push.get(n["agent"]) == "fast" and n.get("event") in events]
    unpushed = [n for n in owed if (n["agent"], n["number"]) not in pushed]

    # Writes' answer to the notice seen: the run's writes are matched to their events by
    # (agent, verb), in order.
    by_av = defaultdict(list)
    for e in sorted(events.values(), key=lambda e: e["stamp"]):
        by_av[(e["actor"], e["verb"])].append(e)
    ack_of = {}
    pos = Counter()
    for x in sorted((x for x in load.log if x.get("code") == 0 and x.get("op") in op_verb),
                    key=lambda x: x["answered"]):
        k = (x["agent"], op_verb[x["op"]])
        lst = by_av.get(k, [])
        if pos[k] < len(lst):
            ack_of[id(lst[pos[k]])] = x["answered"]
        pos[k] += 1
    ev_by_id = {eid: e for eid, e in events.items()}
    ack_to_seen = []
    for n in got:
        e = ev_by_id.get(n.get("event"))
        t = seen_at.get((n["agent"], n["number"]))
        if e and t and id(e) in ack_of:
            ack_to_seen.append(t - ack_of[id(e)])

    m = None
    if metrics_before and metrics_after:
        d = {le: metrics_after["buckets"].get(le, 0) - metrics_before["buckets"].get(le, 0)
             for le in metrics_after["buckets"]}
        mine = bucket_counts(inbox_row)
        m = {"metric_count": metrics_after["count"] - metrics_before["count"],
             "notices_from_feed": len(inbox_row),
             "metric_buckets": d, "measured_buckets": mine,
             "metric_p50_p95_p99": [bucket_quantile(d, q) for q in (0.5, 0.95, 0.99)],
             "measured_p50_p95_p99_bucket": [bucket_quantile(mine, q) for q in (0.5, 0.95, 0.99)],
             "seen_buckets": bucket_counts(inbox_seen),
             "seen_p50_p95_p99_bucket": [bucket_quantile(bucket_counts(inbox_seen), q)
                                         for q in (0.5, 0.95, 0.99)],
             "pushes": {k: metrics_after["pushes"].get(k, 0) - metrics_before["pushes"].get(k, 0)
                        for k in metrics_after["pushes"]}}
    codes = Counter(x.get("code") for x in load.log if "code" in x)
    return {
        "events": len(events), "change_sets": len(by_stamp), "events_missed_by_live_stream": len(missed_by_live),
        "notices": len(got), "notices_expected": len(want) + sum(len(g) for g in ready.values()),
        "missing": len(missing) + len(r_missing) * len(load.watchers) + len(r_partial),
        "ready": {"events": len(ready), "sent_to_all": r_sent, "none_task_moved_on": r_absent,
                  "none_late": len(r_missing), "partial": len(r_partial)},
        "invented": len(extra), "repeated": sum(c - 1 for c in dups.values()),
        "notices_from_no_run_event": len(other),
        "examples": {"missing": [list(x) for x in missing[:5]], "invented": [list(x) for x in extra[:5]],
                     "repeated": [list(k) for k in list(dups)[:5]]},
        "lost_writes": lost_writes, "write_codes": {str(k): v for k, v in codes.items()},
        "write_errors": [x for x in load.log if "error" in x][:10],
        "renew_failures": load.renew_failures[:10],
        "late_change_sets": len(live.late), "late_max_ms": max((x["below_ms"] for x in live.late), default=0),
        "lag_s": {"feed_visible": stats(feed_visible), "inbox_row": stats(inbox_row),
                  "inbox_seen": stats(inbox_seen), "ack_to_inbox_seen": stats(ack_to_seen),
                  "push_fast": stats(push_fast), "push_hang": stats(push_hang)},
        "push": {"batches": Counter(b["path"] for b in stubs.batches), "bad_signatures": stubs.bad_signatures,
                 "owed_fast": len(owed), "unpushed_fast": len(unpushed), "repeated_pushes": push_repeats,
                 "unpushed_examples": [[n["agent"], n["number"], n["created_at"]] for n in unpushed[:20]]},
        "metric": m,
    }


_READERS = {}


def readers_of(load):
    return _READERS.get(id(load), {})


def client_server(c):
    return f"http://{c.host}:{c.port}"


# ---- run and clock ----------------------------------------------------------------------


def stack_for(args):
    st = Stack(args)
    if not st.m:
        raise SystemExit(f"no stack in {st.dir}: run `up` first")
    port = urllib.parse.urlsplit(st.server).port
    if port == L.DEPLOYMENT_PORT:
        raise SystemExit("refusing the deployment's port")
    return st


def projects_for(args, client):
    if args.project:
        return args.project
    out = []
    for i in range(args.new_projects):
        key = f"{args.run_id}p{i:02d}"
        st, b = client.call("POST", "/projects", {"key": key, "name": f"notifier load {key}"})
        if st not in (200, 201, 409):
            raise SystemExit(f"project {key}: {st} {b}")
        out.append(key)
    return out


def begin(args, st):
    token = st.token()
    admin = Client(st.server, token, f"{MACHINE}:{args.run_id}-admin")
    with open(st.path("cfg", "webhook.secret")) as f:
        secret = f.read().strip()
    stubs = Stubs(st.m["stub_port"], secret, hang=args.hang_seconds)
    projects = projects_for(args, admin)
    load = Load(args, st.server, token, projects, args.run_id)
    return token, admin, stubs, load


def start_readers(load):
    readers = {a: InboxReader(load.client(a)).start() for a in load.writers + load.watchers}
    _READERS[id(load)] = readers
    return readers


def finish(args, st, load, admin, stubs, live, readers, start_stamp, before, mon, mem, extra):
    load.stop.set()
    time.sleep(args.drain)
    after = scrape(admin)
    for r in readers.values():
        r.stop.set()
    live.stop.set()
    result = audit(load, admin, live, start_stamp, stubs, before, after, args.ready_grace)
    load.teardown()
    stubs.close()
    result.update(extra)
    result.update({"run_id": args.run_id, "label": args.label, "rate": args.rate,
                   "writers": len(load.writers), "watchers": len(load.watchers),
                   "push_targets": dict(Counter(load.push.values())),
                   "projects": len(load.projects), "conditions": mon.summary() if mon else None,
                   "memory_mib": mem.summary() if mem else None})
    with open(args.out, "a") as f:
        f.write(json.dumps(result, default=str) + "\n")
    print_summary(result)
    verdict = (result["missing"] == 0 and result["invented"] == 0 and result["repeated"] == 0
               and not result["lost_writes"])
    print("AUDIT", "PASS" if verdict else "FAIL")
    return verdict


def cmd_run(args):
    st = stack_for(args)
    token, admin, stubs, load = begin(args, st)
    cg = {n: st.cgroup(f"{st.m['unit']}-{n}") for n in ("surreal", "musterd")}
    start_stamp = int((time.time() - 2) * 1000) << 16
    live = StreamReader(load.client(f"{MACHINE}:{args.run_id}-stream")).start()
    time.sleep(2)
    before = scrape(admin)
    readers = start_readers(load)
    with L.Monitor("local") as mon, L.MemSampler({k: v for k, v in cg.items() if v}) as mem, \
            Host(args, load.stop) as host:
        load.setup()
        gate = threading.Event()
        gate.set()
        threads = [threading.Thread(target=load.writer, args=(i, gate), daemon=True)
                   for i in range(len(load.writers))]
        threads.append(threading.Thread(target=load.renewer, daemon=True))
        for t in threads:
            t.start()
        t0 = time.time()
        load.stop.wait(args.duration)
        load.stop.set()
        for t in threads:
            t.join(timeout=60)
        elapsed = time.time() - t0
    ok = finish(args, st, load, admin, stubs, live, readers, start_stamp, before, mon, mem,
                {"duration_s": round(elapsed, 1), "kind": "run", "host": host.summary()})
    ok = ok and not host.tripped
    sys.exit(0 if ok else 1)


def cmd_clock(args):
    st = stack_for(args)
    if not st.m.get("faketime"):
        raise SystemExit("the stack wasn't started with --faketime")
    with open(st.path("faketime")) as f:
        offset = int(f.read().strip())
    if offset <= 10:
        raise SystemExit(f"the clock offset is {offset:+d} s: start the stack with --faketime +60 or more")
    token, admin, stubs, load = begin(args, st)
    start_stamp = int((time.time() + offset - 2) * 1000) << 16
    live = StreamReader(load.client(f"{MACHINE}:{args.run_id}-stream")).start()
    time.sleep(2)
    readers = start_readers(load)
    ready_log, probe_stop = [], threading.Event()

    def probe():
        while not probe_stop.wait(0.5):
            try:
                c = http.client.HTTPConnection("127.0.0.1", st.m["port"], timeout=2)
                c.request("GET", "/readyz")
                ready_log.append((time.time(), c.getresponse().status))
            except OSError:
                ready_log.append((time.time(), None))

    threading.Thread(target=probe, daemon=True).start()
    with L.Monitor("local") as mon:
        load.setup()
        gate = threading.Event()
        gate.set()
        threads = [threading.Thread(target=load.writer, args=(i, gate), daemon=True)
                   for i in range(len(load.writers))]
        threads.append(threading.Thread(target=load.renewer, daemon=True))
        for t in threads:
            t.start()
        load.stop.wait(args.before)
        newest_before = live.newest
        t_step = time.time()
        st.set_offset(0)  # the clock steps back by `offset` for both processes
        time.sleep(args.step_wait)
        t_restart = time.time()
        if args.restart in ("surreal", "both"):
            st.stop("surreal", kill=True)
        if args.restart in ("musterd", "both"):
            # Killed, not stopped: with a `GET /v1/stream` open, a stop waits out systemd's
            # 90-second timeout before its SIGKILL (issue #216), long enough for the clock to
            # pass the newest stamp, which would leave nothing to test.
            st.stop("musterd", kill=True)
        if args.restart in ("surreal", "both"):
            st.start_surreal()
        if args.restart in ("musterd", "both"):
            st.start_musterd()
        t_up = time.time()
        # Writers keep trying; the first answered write after the restart marks recovery.
        deadline = t_up + offset + 120
        first_ok = None
        while time.time() < deadline and first_ok is None:
            time.sleep(0.5)
            ok = [x["answered"] for x in load.log if x.get("code") == 0 and x.get("sent", 0) > t_restart]
            first_ok = min(ok) if ok else None
        load.stop.wait(args.after)
        load.stop.set()
        for t in threads:
            t.join(timeout=60)
    probe_stop.set()
    after_events = [e for e in live.events.values() if e["seen"] > t_step]
    below = [e for e in after_events if e["stamp"] <= newest_before]
    refused = Counter(x.get("code") for x in load.log
                      if x.get("sent", 0) >= t_step and (first_ok is None or x["sent"] < first_ok))
    newest_s = (newest_before >> 16) / 1000.0
    not_ready = [t for t, s in ready_log if t >= t_step and s != 200]
    extra = {"kind": "clock", "offset_s": offset, "restart": args.restart,
             "step_at": t_step, "restart_at": t_restart, "up_at": t_up,
             "first_write_after_restart_at": first_ok,
             "refused_from_step_s": round((first_ok - t_step), 2) if first_ok else None,
             "clock_passes_newest_after_step_s": round(newest_s - t_step, 2),
             "answers_between_step_and_recovery": {str(k): v for k, v in refused.items()},
             "events_after_step_at_or_below_newest_stamp": len(below),
             "readyz_not_ready_s": round(max(not_ready) - min(not_ready), 1) if not_ready else 0,
             "readyz_last_not_ready_after_step_s": round(max(not_ready) - t_step, 1) if not_ready else None}
    if args.raw:
        with open(args.raw, "w") as f:
            json.dump({"log": load.log, "readyz": ready_log, "late": live.late,
                       "stamps_after_step": sorted((e["stamp"], e["seen"], e["verb"]) for e in after_events),
                       "newest_before": newest_before}, f)
    ok = finish(args, st, load, admin, stubs, live, readers, start_stamp, None, mon, None, extra)
    ok = ok and not below and first_ok is not None
    print("CLOCK", "PASS" if ok else "FAIL")
    sys.exit(0 if ok else 1)


# ---- report -----------------------------------------------------------------------------


def print_summary(r):
    print(f"\n== {r.get('label') or r['run_id']} ({r['kind']}, {r['rate']} writes/s, "
          f"{r['writers']} writers, {r['watchers']} watchers, push {r['push_targets']})")
    print(f"events {r['events']} in {r['change_sets']} change sets; notices {r['notices']} "
          f"(expected {r['notices_expected']}): missing {r['missing']}, invented {r['invented']}, "
          f"repeated {r['repeated']}; lost writes {r['lost_writes'] or 0}; "
          f"late change sets {r['late_change_sets']} (max {r['late_max_ms']} ms below)")
    print(f"  ready {r.get('ready')}")
    for k, s in r["lag_s"].items():
        if s.get("n"):
            print(f"  {k:<18} n={s['n']:>6}  p50 {s['p50']:7.3f}  p95 {s['p95']:7.3f}  "
                  f"p99 {s['p99']:7.3f}  max {s['max']:7.3f} s")
    print(f"  push {r['push']}")
    if r.get("metric"):
        m = r["metric"]
        print(f"  metric count {m['metric_count']:.0f} vs notices from the feed {m['notices_from_feed']}; "
              f"p50/p95/p99 bucket: metric {m['metric_p50_p95_p99']}, "
              f"created_at {m['measured_p50_p95_p99_bucket']}, seen {m.get('seen_p50_p95_p99_bucket')}; "
              f"pushes {m['pushes']}")
    if r.get("memory_mib"):
        print(f"  memory (MiB peaks) {r['memory_mib']}")
    if r.get("conditions"):
        print(f"  conditions {r['conditions']}")
    if r.get("host"):
        print(f"  host {r['host']}")
    if r["kind"] == "clock":
        keys = ("offset_s", "restart", "refused_from_step_s", "answers_between_step_and_recovery",
                "events_after_step_at_or_below_newest_stamp", "readyz_last_not_ready_after_step_s")
        print("  clock " + ", ".join(f"{k} {r[k]}" for k in keys))
    print(f"  write answers {r['write_codes']}; renew failures {r['renew_failures']}")


def cmd_report(args):
    for path in args.files:
        with open(path) as f:
            for line in f:
                if line.strip():
                    print_summary(json.loads(line))


# ---- main -------------------------------------------------------------------------------


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)

    p = sub.add_parser("up")
    p.add_argument("--dir", required=True, help="the stack's directory, on the disk measured")
    p.add_argument("--unit", default="notifier-load", help="the units' name prefix")
    p.add_argument("--src", default=REPO, help="the checkout musterd was built from")
    p.add_argument("--musterd", required=True, help="a musterd built with `cargo build --release`")
    p.add_argument("--surreal", default=os.path.expanduser("~/.local/opt/surreal-4.0.1/surreal"))
    p.add_argument("--surreal-port", type=int, required=True)
    p.add_argument("--port", type=int, required=True, help="musterd's, on 127.0.0.1")
    p.add_argument("--stub-port", type=int, required=True, help="the webhook stubs', on 127.0.0.1")
    p.add_argument("--surreal-max", default="1536M")
    p.add_argument("--musterd-max", default="368M")
    p.add_argument("--faketime", type=int, help="start both on a clock this many seconds ahead")
    p.add_argument("--faketime-lib", help="libfaketimeMT.so.1")
    p.set_defaults(func=cmd_up)

    p = sub.add_parser("start", help="start a stack that `down` stopped, with its data")
    p.add_argument("--dir", required=True)
    p.set_defaults(func=cmd_start)

    p = sub.add_parser("down")
    p.add_argument("--dir", required=True)
    p.set_defaults(func=cmd_down)

    def load_args(p):
        p.add_argument("--dir", required=True)
        p.add_argument("--run-id", required=True, help="names the run's agents and projects")
        p.add_argument("--label", default="")
        p.add_argument("--project", action="append", help="existing projects to write in; "
                       "without, --new-projects are made")
        p.add_argument("--new-projects", type=int, default=4)
        p.add_argument("--writers", type=int, default=12)
        p.add_argument("--watchers", type=int, default=8, help="N4: 20 agents with the writers")
        p.add_argument("--held", type=int, default=2, help="claims each writer holds all run")
        p.add_argument("--rate", type=float, default=1.0, help="writes per second, all writers")
        p.add_argument("--renew-every", type=float, default=240.0)
        p.add_argument("--hang", action="store_true", help="push one watcher to the hanging webhook")
        p.add_argument("--hang-seconds", type=float, default=30.0)
        p.add_argument("--drain", type=float, default=25.0, help="seconds after the last write")
        p.add_argument("--seed", type=int, default=4)
        p.add_argument("--ready-grace", type=float, default=3.0,
                       help="a create or unblock may go without `ready` when the task's next "
                       "event follows within this many seconds (see expected_notices)")
        p.add_argument("--out", default="notifier-load.jsonl")
        p.add_argument("--raw", help="also write every write attempt and probe to this JSON file")
        p.add_argument("--min-available", type=int, default=1536,
                       help="stop the run when the host's MemAvailable falls under this, MiB")
        p.add_argument("--max-swap-growth", type=int, default=512,
                       help="stop the run when swap in use grows by more than this, MiB")
        p.add_argument("--ci-repo", action="append",
                       default=["aacruzgon/muster", "aacruzgon/hfs-Cassandra-CS4411",
                                "aacruzgon/cs4471-dynamism", "aacruzgon/cs4470-ed-simulation"],
                       help="repositories whose CI runs on this host, for the conditions")

    p = sub.add_parser("run")
    load_args(p)
    p.add_argument("--duration", type=float, default=600.0)
    p.set_defaults(func=cmd_run)

    p = sub.add_parser("clock")
    load_args(p)
    p.add_argument("--before", type=float, default=60.0, help="seconds of load before the step")
    p.add_argument("--step-wait", type=float, default=5.0, help="seconds between step and restart")
    p.add_argument("--after", type=float, default=60.0, help="seconds of load after recovery")
    p.add_argument("--restart", choices=("surreal", "musterd", "both"), default="both")
    p.set_defaults(func=cmd_clock)

    p = sub.add_parser("report")
    p.add_argument("files", nargs="+")
    p.set_defaults(func=cmd_report)

    args = ap.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
