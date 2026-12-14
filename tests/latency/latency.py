#!/usr/bin/env python3
"""Client-side latency of `musterd`, for Gate 1 (N2, N3) and Phase 4's load test.

Standard library only. Subcommands:

  seed       fill a test database through the HTTP API to N4's scale (or a fraction of it)
  measure    time `ready`, `show`, claim and close from the client, by the HTTP request
             alone and by the real `muster` CLI process, and print p50/p95/p99/max
  contend    1..N claimers racing `claim --next` on one project's ready set (issues #90
             and #94): latency, the Busy (exit 5) rate and attempts over the CLI's 1 s
  mixed      N clients running a mix of reads, claims and closes, notes and searches (in a
             project and across every project) for a set time, with each process's memory
             sampled from its cgroup (issue #106)
  links      N agents each looping claim, links and unlinks, notes, close, paced to a total
             write rate: how many link writes answer Busy after the store's retries (#105)
  gaps       claim, note and close by one client with a fixed idle gap before each write
             (#101): the time of a write that follows the server being idle
  serverlog  musterd's own per-request time from its access log (`latency_us`), by
             command, for the agents a run used: a lower bound on the client's time
  report     percentiles from the samples files `measure`, `contend` and `gaps` write

Every request goes on a new TCP connection, as each `muster` process opens its own.
`--pc-ssh` samples the server host's load average and running CI jobs every 10 s during a
run and marks the run `dirty` when a CI job (`Runner.Worker`) was seen; the Mac's load
average is sampled beside it. See docs/testing.md, "Client-side latency".
"""

import argparse
import concurrent.futures as cf
import http.client
import json
import os
import random
import secrets
import socket
import subprocess
import sys
import threading
import time
import tomllib
import urllib.parse

# `musterd` refuses a CLI older than its `Muster-Min-CLI-Version`: keep this at the
# workspace's version (Cargo.toml).
CLI_VERSION = "0.2.0"
BUSY, UNREACHABLE = 5, 6
# The deployment's `musterd` port (docs/topology.md, "Addresses and ports"): `seed`,
# `measure`, `contend`, `mixed` and `links` write, so they refuse it unless told otherwise.
DEPLOYMENT_PORT = 7070


# ---- HTTP -------------------------------------------------------------------------------


class OneWriteConnection(http.client.HTTPConnection):
    """A connection that sends a request's head and its body in one write, with
    `TCP_NODELAY` set, as the CLI's `ureq` sets it. `http.client` sets `TCP_NODELAY` itself
    (3.9 and later, at least), but writes the head and the body separately, so a write's
    body went in a second segment, and `musterd`'s `latency_us`, which starts once the
    head is in, timed that segment's arrival too."""

    def connect(self):
        super().connect()
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)

    def _send_output(self, message_body=None, encode_chunked=False):
        if isinstance(message_body, (bytes, bytearray)) and not encode_chunked:
            self._buffer.extend((b"", b""))
            head = b"\r\n".join(self._buffer)
            del self._buffer[:]
            self.send(head + bytes(message_body))
            return
        super()._send_output(message_body, encode_chunked)


class Api:
    """`musterd`'s `/v1` API, as the CLI calls it: the machine token, the agent header, a
    quoted idempotency key on every write, and a new connection per request unless `keep`."""

    def __init__(self, server, token, agent, timeout=10.0, keep=False):
        u = urllib.parse.urlsplit(server)
        if u.scheme != "http":
            raise SystemExit("server must be http://host:port")
        self.host, self.port = u.hostname, u.port or 80
        self.token, self.agent, self.timeout, self.keep = token, agent, timeout, keep
        self.conn = None

    def _connection(self):
        if self.keep and self.conn is not None:
            return self.conn
        c = OneWriteConnection(self.host, self.port, timeout=self.timeout)
        if self.keep:
            self.conn = c
        return c

    def call(self, method, path, body=None, query=None):
        """Returns (status, parsed JSON or None, seconds, request id)."""
        url = "/v1" + path
        if query:
            url += "?" + urllib.parse.urlencode(query)
        headers = {
            "Authorization": f"Bearer {self.token}",
            "Accept": "application/json",
            "Muster-Agent": self.agent,
            "Muster-CLI-Version": CLI_VERSION,
        }
        data = None
        if method != "GET":
            headers["Idempotency-Key"] = f'"{secrets.token_hex(16)}"'
            if body is not None:
                data = json.dumps(body).encode()
                headers["Content-Type"] = "application/json"
        start = time.perf_counter()
        c = self._connection()
        try:
            c.request(method, url, body=data, headers=headers)
            r = c.getresponse()
            raw = r.read()
        except Exception:
            self.conn = None
            c.close()
            raise
        elapsed = time.perf_counter() - start
        if not self.keep:
            c.close()
        try:
            parsed = json.loads(raw) if raw else None
        except ValueError:
            parsed = None
        return r.status, parsed, elapsed, r.getheader("X-Request-Id")


def exit_code_of(status, body):
    """The CLI's exit code for an answer: 0 on success, else the problem's code."""
    if 200 <= status < 300:
        return 0
    if isinstance(body, dict):
        for key in ("code", "exit_code"):
            if isinstance(body.get(key), int):
                return body[key]
    return 1


def read_token(path):
    with open(os.path.expanduser(path)) as f:
        return f.read().strip()


# ---- Conditions -------------------------------------------------------------------------


class Monitor:
    """Samples both machines' load and the server host's CI jobs every `every` seconds."""

    PC_PROBE = (
        "cat /proc/loadavg; pgrep -f '[R]unner[.]Worker' >/dev/null && echo CI-JOB || echo no-ci; "
        "pgrep -f '[c]argo (build|test|clippy)' >/dev/null && echo CARGO || echo no-cargo"
    )

    def __init__(self, pc_ssh, every=10.0):
        self.pc_ssh, self.every = pc_ssh, every
        self.samples, self._stop = [], threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def probe(self):
        s = {"t": time.time(), "mac_load": os.getloadavg()[0]}
        if self.pc_ssh:
            try:
                cmd = (["sh", "-c", self.PC_PROBE] if self.pc_ssh == "local"
                       else ["ssh", "-o", "ConnectTimeout=5", self.pc_ssh, self.PC_PROBE])
                out = subprocess.run(cmd, capture_output=True, text=True, timeout=15).stdout.split("\n")
                s["pc_load"] = float(out[0].split()[0])
                s["ci_job"] = out[1].strip() == "CI-JOB"
                s["cargo"] = out[2].strip() == "CARGO"
            except Exception as e:  # a failed probe is recorded, not fatal
                s["probe_error"] = str(e)
        self.samples.append(s)
        return s

    def _run(self):
        while not self._stop.wait(self.every):
            self.probe()

    def __enter__(self):
        self.probe()
        self._thread.start()
        return self

    def __exit__(self, *exc):
        self._stop.set()
        self._thread.join()
        self.probe()

    def summary(self):
        def span(key):
            v = [s[key] for s in self.samples if key in s]
            return [min(v), max(v)] if v else None

        return {
            "mac_load": span("mac_load"),
            "pc_load": span("pc_load"),
            "ci_job_seen": any(s.get("ci_job") for s in self.samples),
            "cargo_seen": any(s.get("cargo") for s in self.samples),
            "probes": len(self.samples),
            "dirty": any(s.get("ci_job") for s in self.samples),
        }


class MemSampler:
    """Samples each named cgroup v2 directory every `every` seconds and keeps the maximum
    of each figure: `memory.current` (charged), `anon` and `inactive_file` from
    `memory.stat`, the working set (`current` less `inactive_file`, as `muster doctor`
    counts it), `memory.swap.current`, and the resident size (`VmRSS`) of the cgroup's
    first process. `memory.peak` (since the cgroup was made) is read at the end. Figures
    are MiB. A cgroup that can't be read is recorded, not fatal."""

    def __init__(self, cgroups, every=1.0):
        self.cgroups, self.every = cgroups, every
        self.peak = {name: {} for name in cgroups}
        self.errors, self._stop = {}, threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    @staticmethod
    def _read(path):
        with open(path) as f:
            return f.read()

    def probe_one(self, path):
        mib = 1 << 20
        cur = int(self._read(f"{path}/memory.current"))
        stat = dict(line.split() for line in self._read(f"{path}/memory.stat").splitlines())
        out = {"current": cur / mib, "anon": int(stat["anon"]) / mib,
               "working_set": max(0, cur - int(stat["inactive_file"])) / mib}
        try:
            out["swap"] = int(self._read(f"{path}/memory.swap.current")) / mib
        except OSError:
            pass
        procs = self._read(f"{path}/cgroup.procs").split()
        if procs:
            for line in self._read(f"/proc/{procs[0]}/status").splitlines():
                if line.startswith("VmRSS:"):
                    out["rss"] = int(line.split()[1]) / 1024
        return out

    def probe(self):
        for name, path in self.cgroups.items():
            try:
                for k, v in self.probe_one(path).items():
                    self.peak[name][k] = max(self.peak[name].get(k, 0.0), v)
            except (OSError, ValueError, KeyError) as e:
                self.errors[name] = str(e)

    def _run(self):
        while not self._stop.wait(self.every):
            self.probe()

    def __enter__(self):
        self.probe()
        self._thread.start()
        return self

    def __exit__(self, *exc):
        self._stop.set()
        self._thread.join()
        self.probe()
        for name, path in self.cgroups.items():
            try:
                self.peak[name]["cgroup_peak"] = int(self._read(f"{path}/memory.peak")) / (1 << 20)
                self.peak[name]["max"] = self._read(f"{path}/memory.max").strip()
            except OSError as e:
                self.errors[name] = str(e)

    def summary(self):
        out = {n: {k: (round(v, 1) if isinstance(v, float) else v) for k, v in p.items()}
               for n, p in self.peak.items()}
        if self.errors:
            out["errors"] = self.errors
        return out


def parse_cgroups(specs):
    """`NAME=PATH` pairs; a relative PATH is under /sys/fs/cgroup."""
    out = {}
    for spec in specs or ():
        name, _, path = spec.partition("=")
        out[name] = path if path.startswith("/") else f"/sys/fs/cgroup/{path}"
    return out


# ---- Statistics -------------------------------------------------------------------------


def pct(sorted_values, p):
    """Nearest-rank percentile."""
    if not sorted_values:
        return float("nan")
    k = max(0, min(len(sorted_values) - 1, -(-p * len(sorted_values) // 100) - 1))
    return sorted_values[int(k)]


def stats_ms(seconds):
    v = sorted(x * 1000 for x in seconds)
    return {
        "n": len(v),
        "p50": pct(v, 50),
        "p95": pct(v, 95),
        "p99": pct(v, 99),
        "max": v[-1] if v else float("nan"),
    }


def fmt_row(label, s, extra=""):
    return (f"{label:<28} n={s['n']:>5}  p50 {s['p50']:7.1f}  p95 {s['p95']:7.1f}  "
            f"p99 {s['p99']:7.1f}  max {s['max']:7.1f} ms{extra}")


# ---- seed -------------------------------------------------------------------------------

WORDS = ("radio anchor ranging firmware antenna packet clock drift sync parser buffer "
         "decoder schema index lease claim reaper notifier backup restore export import "
         "socket token peer webhook render shader camera timeline audio frame codec").split()


def text(rng, n):
    return " ".join(rng.choice(WORDS) for _ in range(n))


def seed_project(args, token, key, rng):
    """One project, by one worker (creates in a project share its counter, so they are
    serial within it). The mix is a mature project's: most tasks closed, a backlog of open
    ones, some blocked on others, some epics with children, notes on some."""
    api = Api(args.server, token, f"{args.machine}:seed", keep=True)
    st, body, _, _ = api.call("POST", "/projects", {"key": key, "name": f"Load {key}"})
    if st not in (200, 201, 409):
        raise RuntimeError(f"project {key}: {st} {body}")
    n = args.tasks
    n_epics = max(1, n // 200)
    n_open = int(n * args.open_fraction)
    ids, epics, writes = [], [], 0
    for i in range(n):
        epic = i < n_epics
        b = {
            "project": key,
            "title": text(rng, rng.randint(3, 9)),
            "body": text(rng, rng.randint(10, 80)),
            "kind": "epic" if epic else rng.choice(("task", "task", "task", "bug", "chore")),
            "priority": rng.choice((0, 1, 2, 2, 2, 3, 3, 4)),
            "labels": rng.sample(("ui", "store", "cli", "server", "docs", "ops"), rng.randint(0, 2)),
        }
        st, t, _, _ = api.call("POST", "/tasks", b)
        writes += 1
        if st not in (200, 201):
            raise RuntimeError(f"create in {key}: {st} {t}")
        (epics if epic else ids).append(t["id"])
    # The newest `n_open` stay open; the rest are closed, as a project's history is.
    to_close = ids[: max(0, len(ids) - n_open)]
    open_ids = ids[len(to_close):]
    for tid in to_close:
        st, t, _, _ = api.call("POST", f"/tasks/{tid}/close",
                               {"outcome": "done", "force": True, "report": text(rng, 12)})
        writes += 1
        if st not in (200, 201):
            raise RuntimeError(f"close {tid}: {st} {t}")
    # Children for each epic, from both closed and open tasks. A child drawn by two epics
    # can't take a second parent, so a few are refused (422) by design.
    tally = {}
    for e in epics:
        for child in rng.sample(ids, min(len(ids), 10)):
            writes += seed_write(args, api, tally, "parent_of", f"/tasks/{e}/links",
                                 {"kind": "parent_of", "to": child})
    # A tenth of the open tasks blocked by another open task (a chain never cycles: the
    # blocker is always older).
    for k in range(1, len(open_ids), 10):
        writes += seed_write(args, api, tally, "blocks", f"/tasks/{open_ids[k - 1]}/links",
                             {"kind": "blocks", "to": open_ids[k]})
    # Notes on one task in ten.
    for tid in rng.sample(ids, len(ids) // 10):
        writes += seed_write(args, api, tally, "note", f"/tasks/{tid}/notes",
                             {"kind": rng.choice(("progress", "finding")),
                              "body": text(rng, rng.randint(8, 40))})
    return key, writes, tally


def seed_write(args, api, tally, what, path, body):
    """One link or note write, retried with backoff while it is answered Busy (every link
    change in the database bumps `counter:graph`, so links from parallel workers conflict
    even across projects; docs/concurrency.md). Its outcome is counted in `tally[what]`:
    `ok`, `busy` (still Busy after `--busy-retries`), or the HTTP status it was refused
    with; `retried` counts the Busy answers that a retry got past. Returns the writes made."""
    t = tally.setdefault(what, {})
    for attempt in range(args.busy_retries + 1):
        st, b, _, _ = api.call("POST", path, body)
        if 200 <= st < 300:
            outcome = "ok"
            break
        if exit_code_of(st, b) != BUSY:
            outcome = str(st)
            break
        outcome = "busy"
        if attempt < args.busy_retries:
            t["retried"] = t.get("retried", 0) + 1
            time.sleep(random.uniform(0.05, 0.25) * (1 << min(attempt, 4)))
    t[outcome] = t.get(outcome, 0) + 1
    return 1


def fmt_tally(tally):
    return "; ".join(f"{what} " + ", ".join(f"{k} {v}" for k, v in sorted(t.items()))
                     for what, t in sorted(tally.items()))


def cmd_seed(args):
    token = read_token(args.token)
    keys = [f"{args.prefix}{i:02d}" for i in range(args.first, args.first + args.projects)]
    start, done, writes, total = time.time(), 0, 0, {}
    with cf.ThreadPoolExecutor(args.workers) as pool:
        futures = [pool.submit(seed_project, args, token, k, random.Random(k)) for k in keys]
        for f in cf.as_completed(futures):
            key, w, tally = f.result()
            done += 1
            writes += w
            for what, t in tally.items():
                for k, v in t.items():
                    total.setdefault(what, {})[k] = total.setdefault(what, {}).get(k, 0) + v
            el = time.time() - start
            print(f"{key} done: {done}/{len(keys)} projects, {writes} writes, "
                  f"{writes / el:.0f} writes/s, {el:.0f} s; {fmt_tally(tally)}", flush=True)
    print(f"links and notes: {fmt_tally(total)}", flush=True)
    lost = sum(t.get("busy", 0) for t in total.values())
    if lost:
        print(f"WARNING: {lost} link or note writes were still Busy after "
              f"{args.busy_retries} retries, so the data is short of the mix", flush=True)


# ---- measure ----------------------------------------------------------------------------


class Pool:
    """Task ids in the measured projects, read from the server: open ones to claim, any to show."""

    def __init__(self, api, projects, need_open):
        self.ready, self.any = [], []
        for p in projects:
            st, lst, _, _ = api.call("GET", "/ready", query={"project": p, "limit": 1000})
            self.ready += [t["id"] for t in lst["tasks"]]
            # `list` gives a page at a time: follow `next` to the project's last task.
            query = {"project": p, "limit": 500}
            while True:
                st, lst, _, _ = api.call("GET", "/tasks", query=query)
                self.any += [t["id"] for t in lst["tasks"]]
                if "next" not in lst:
                    break
                query["after"] = lst["next"]
        random.shuffle(self.ready)
        if len(self.ready) < need_open:
            raise SystemExit(f"only {len(self.ready)} ready tasks; {need_open} needed")


def run_cli(args, cli_args, agent):
    env = dict(os.environ, XDG_CONFIG_HOME=args.config_home, MUSTER_AGENT=agent)
    env.pop("MUSTER_TOKEN", None)
    env.pop("MUSTER_TASK", None)
    start = time.perf_counter()
    p = subprocess.run([args.muster, *cli_args], env=env, capture_output=True, text=True)
    return p.returncode, p.stdout, time.perf_counter() - start


def measure_one(args, api, pool, command, via, agent, samples):
    """`samples` timed calls of `command` by `via`. A claim is followed by an untimed release
    (by http) so the next one finds work; a close is preceded by an untimed claim."""
    out, setup_failures = [], []
    limit = args.ready_limit
    project_query = {"project": args.project[0], "limit": limit}
    # The CLI's own default is 20; any other page is passed as `--limit`.
    limit_args = [] if limit == 20 else ["--limit", str(limit)]
    while len(out) < samples and len(setup_failures) < samples:
        if command == "ready":
            if via == "http":
                st, b, s, _ = api.call("GET", "/ready", query=project_query)
                out.append((s, exit_code_of(st, b)))
            else:
                rc, _, s = run_cli(args, ["ready", "--project", args.project[0], *limit_args], agent)
                out.append((s, rc))
        elif command == "ready-all":  # no project: every project's ready tasks
            if via == "http":
                st, b, s, _ = api.call("GET", "/ready", query={"limit": limit})
                out.append((s, exit_code_of(st, b)))
            else:
                rc, _, s = run_cli(args, ["ready", *limit_args], agent)
                out.append((s, rc))
        elif command == "show":
            tid = random.choice(pool.any)
            if via == "http":
                st, b, s, _ = api.call("GET", f"/tasks/{tid}")
                out.append((s, exit_code_of(st, b)))
            else:
                rc, _, s = run_cli(args, ["show", tid], agent)
                out.append((s, rc))
        elif command in ("claim", "close"):
            tid = pool.ready.pop()
            if command == "claim":
                if via == "http":
                    st, b, s, _ = api.call("POST", f"/tasks/{tid}/claim", {})
                    rc, tok = exit_code_of(st, b), (b or {}).get("token")
                else:
                    rc, so, s = run_cli(args, ["claim", tid, "--json"], agent)
                    tok = json.loads(so)["token"] if rc == 0 else None
                out.append((s, rc))
                if tok:  # untimed: give it back, still open, still ready
                    api.call("POST", f"/tasks/{tid}/release", {"token": tok})
                    pool.ready.insert(0, tid)
            else:
                st, b, _, _ = api.call("POST", f"/tasks/{tid}/claim", {})  # untimed
                tok = (b or {}).get("token")
                if tok is None:
                    # The setup claim failed (busy, say): no close to time. Count it apart,
                    # wait out a refusal, and take the next task.
                    setup_failures.append(exit_code_of(st, b))
                    time.sleep(1)
                    continue
                if via == "http":
                    st, b, s, _ = api.call("POST", f"/tasks/{tid}/close",
                                           {"outcome": "done", "token": tok, "report": "measured"})
                    out.append((s, exit_code_of(st, b)))
                else:
                    rc, _, s = run_cli(args, ["close", tid, "--token", tok, "--outcome", "done"], agent)
                    out.append((s, rc))
        elif command == "startup":
            rc, _, s = run_cli(args, ["--version"], agent)
            out.append((s, rc))
    if setup_failures:
        print(f"  {command} via {via}: {len(setup_failures)} setup claims failed, exit codes "
              f"{sorted(set(setup_failures))}", flush=True)
    return out


def cmd_measure(args):
    token = read_token(args.token)
    commands = args.commands.split(",")
    vias = args.via.split(",")
    api = Api(args.server, token, f"{args.machine}:lt-setup")
    per = args.samples + args.warmup
    need = sum(per for c in commands if c == "close") * len(vias) + 10
    pool = Pool(api, args.project, need)
    run_id = time.strftime("%Y%m%dT%H%M%S")
    results = []
    with open(args.out, "a") as f:
        for command in commands:
            for via in vias:
                if command == "startup" and via == "http":
                    continue
                agent = f"lt-{run_id[-6:]}-{command}-{via}"
                api_agent = Api(args.server, token, f"{args.machine}:{agent}")
                measure_one(args, api_agent, pool, command, via, agent, args.warmup)
                with Monitor(args.pc_ssh) as mon:
                    t0 = time.time()
                    timed = measure_one(args, api_agent, pool, command, via, agent, args.samples)
                    t1 = time.time()
                cond = mon.summary()
                ok = [s for s, rc in timed if rc == 0]
                codes = {}
                for _, rc in timed:
                    codes[rc] = codes.get(rc, 0) + 1
                rec = {"kind": "measure", "run": run_id, "command": command, "via": via,
                       "ready_limit": args.ready_limit,
                       "agent": f"{args.machine}:{agent}", "server": args.server,
                       "start": t0, "end": t1, "conditions": cond, "exit_codes": codes,
                       "samples_s": [s for s, _ in timed], "stats_ok_ms": stats_ms(ok)}
                f.write(json.dumps(rec) + "\n")
                f.flush()
                results.append(rec)
                flag = "  DIRTY (CI job seen)" if cond["dirty"] else ""
                page = f" --limit {args.ready_limit}" if command.startswith("ready") and args.ready_limit != 20 else ""
                print(fmt_row(f"{command}{page} via {via}", rec["stats_ok_ms"],
                              f"  codes {codes}  load mac {cond['mac_load']} pc {cond['pc_load']}{flag}"),
                      flush=True)


# ---- contend ----------------------------------------------------------------------------


def cmd_contend(args):
    """`claimers` workers each run `claim --next` on the project in a loop (by the CLI, so
    the 1 s per-attempt timeout and its retries are the CLI's own), close what they win,
    and record each claim's time and exit code, until `claims` claims were made in all.
    Each claimer count takes the next `--project` in turn, so each race starts on a full
    ready set."""
    token = read_token(args.token)
    results = []
    with open(args.out, "a") as f:
        for i, n in enumerate(int(x) for x in args.claimers.split(",")):
            project = args.project[i % len(args.project)]
            run_id = time.strftime("%Y%m%dT%H%M%S")
            lock, rows = threading.Lock(), []
            remaining = [args.claims]
            start_gate = threading.Barrier(n)

            def worker(w):
                agent = f"lt-{run_id[-6:]}-c{n}-w{w}"
                api = Api(args.server, token, f"{args.machine}:{agent}")
                start_gate.wait()
                while True:
                    with lock:
                        if remaining[0] <= 0:
                            return
                        remaining[0] -= 1
                    if args.via == "cli":
                        rc, so, s = run_cli(args, ["claim", "--project", project, "--json"], agent)
                        body = json.loads(so) if rc == 0 and so.strip() else {}
                    else:
                        st, body, s, _ = api.call("POST", "/claims", {"project": project})
                        rc = exit_code_of(st, body)
                    with lock:
                        rows.append((s, rc))
                    if rc == 0:
                        api.call("POST", f"/tasks/{body['task']}/close",
                                 {"outcome": "done", "token": body["token"], "report": "contend"})

            with Monitor(args.pc_ssh) as mon:
                t0 = time.time()
                with cf.ThreadPoolExecutor(n) as pool:
                    list(pool.map(worker, range(n)))
                t1 = time.time()
            cond = mon.summary()
            codes = {}
            for _, rc in rows:
                codes[rc] = codes.get(rc, 0) + 1
            ok = [s for s, rc in rows if rc == 0]
            over = sum(1 for s, _ in rows if s > 1.0)
            rec = {"kind": "contend", "run": run_id, "claimers": n, "project": project, "via": args.via,
                   "agents": f"{args.machine}:lt-{run_id[-6:]}-c{n}-", "start": t0, "end": t1,
                   "conditions": cond, "exit_codes": codes, "over_1s": over,
                   "samples_s": [s for s, _ in rows], "stats_ok_ms": stats_ms(ok),
                   "stats_all_ms": stats_ms([s for s, _ in rows])}
            f.write(json.dumps(rec) + "\n")
            f.flush()
            results.append(rec)
            busy = codes.get(BUSY, 0)
            flag = "  DIRTY (CI job seen)" if cond["dirty"] else ""
            print(fmt_row(f"claim --next x{n} via {args.via}", rec["stats_all_ms"],
                          f"  codes {codes}  busy {busy / max(1, len(rows)):.1%}  >1s {over}"
                          f"  load mac {cond['mac_load']} pc {cond['pc_load']}{flag}"), flush=True)


# ---- mixed ------------------------------------------------------------------------------

MIX = "ready=30,show=25,list=10,list-all=1,claim-close=15,note=8,search=6,search-all=1"


class Tally:
    """Per-operation latencies and exit codes, shared by a run's threads."""

    def __init__(self):
        self.lock, self.ops = threading.Lock(), {}

    def add(self, op, seconds, code):
        with self.lock:
            o = self.ops.setdefault(op, {"ok": [], "codes": {}})
            o["codes"][code] = o["codes"].get(code, 0) + 1
            if code == 0:
                o["ok"].append(seconds)

    def summary(self):
        with self.lock:
            return {op: {"n": sum(o["codes"].values()), "codes": o["codes"],
                         "ok_ms": stats_ms(o["ok"])} for op, o in sorted(self.ops.items())}

    def print(self):
        for op, s in self.summary().items():
            print(fmt_row(op, s["ok_ms"], f"  codes {s['codes']}"), flush=True)


def timed(api, tally, op, method, path, body=None, query=None):
    """One call, recorded in `tally` under `op` by its exit code (6 for no answer at all);
    returns (exit code, parsed body)."""
    start = time.perf_counter()
    try:
        st, b, s, _ = api.call(method, path, body, query)
    except (OSError, http.client.HTTPException):
        tally.add(op, time.perf_counter() - start, UNREACHABLE)
        return UNREACHABLE, None
    code = exit_code_of(st, b)
    tally.add(op, s, code)
    return code, b


def search_words(rng):
    return " ".join(rng.sample(WORDS, rng.choice((1, 1, 2))))


def mixed_op(api, tally, rng, op, projects, tasks):
    p = rng.choice(projects)
    if op == "ready":
        timed(api, tally, op, "GET", "/ready", query={"project": p, "limit": 20})
    elif op == "show":
        timed(api, tally, op, "GET", f"/tasks/{p}-{rng.randint(1, tasks)}")
    elif op == "list":  # a page of the project's live work, as an orchestrator looks at it
        timed(api, tally, op, "GET", "/tasks",
              query=[("project", p), ("status", "open"), ("status", "in_progress"), ("status", "blocked")])
    elif op == "list-all":  # the first page of every task the project ever had, the largest
        # page there is (500), as the UI reads it: what costs musterd most (#151)
        timed(api, tally, op, "GET", "/tasks", query={"project": p, "limit": 500})
    elif op == "claim-close":
        code, b = timed(api, tally, "claim", "POST", "/claims", {"project": p})
        if code == 0:
            timed(api, tally, "close", "POST", f"/tasks/{b['task']}/close",
                  {"outcome": "done", "token": b["token"], "report": text(rng, 12)})
    elif op == "note":
        timed(api, tally, op, "POST", f"/tasks/{p}-{rng.randint(1, tasks)}/notes",
              {"kind": rng.choice(("progress", "finding")), "body": text(rng, rng.randint(8, 40))})
    elif op == "search":
        timed(api, tally, op, "GET", "/search", query={"q": search_words(rng), "project": p, "limit": 20})
    elif op == "search-all":
        timed(api, tally, op, "GET", "/search", query={"q": search_words(rng), "limit": 20})
    else:
        raise SystemExit(f"unknown op {op}")


def cmd_mixed(args):
    """`clients` threads, each drawing operations from `--mix` (weights) on random projects
    until `--duration` seconds have passed, with an exponential think time of mean `--think`
    between them (0: none, as fast as the server answers)."""
    token = read_token(args.token)
    mix = [(op, int(w)) for op, w in (x.split("=") for x in args.mix.split(","))]
    ops, weights = [m[0] for m in mix], [m[1] for m in mix]
    run_id = time.strftime("%Y%m%dT%H%M%S")
    tally, deadline = Tally(), time.time() + args.duration

    def client(i):
        rng = random.Random(f"{run_id}-{i}")
        api = Api(args.server, token, f"{args.machine}:mx-{run_id[-6:]}-{i}", timeout=60)
        while time.time() < deadline:
            mixed_op(api, tally, rng, rng.choices(ops, weights)[0], args.project, args.tasks)
            if args.think:
                time.sleep(rng.expovariate(1 / args.think))

    with Monitor(args.pc_ssh) as mon, MemSampler(parse_cgroups(args.cgroup)) as mem:
        t0 = time.time()
        with cf.ThreadPoolExecutor(args.clients) as pool:
            list(pool.map(client, range(args.clients)))
        t1 = time.time()
    rec = {"kind": "mixed", "run": run_id, "label": args.label, "clients": args.clients,
           "mix": args.mix, "think_s": args.think, "projects": len(args.project),
           "start": t0, "end": t1, "conditions": mon.summary(), "memory_mib": mem.summary(),
           "ops": tally.summary()}
    with open(args.out, "a") as f:
        f.write(json.dumps(rec) + "\n")
    print(f"mixed {args.label} [{run_id}]: {args.clients} clients, {t1 - t0:.0f} s, "
          f"load pc {rec['conditions']['pc_load']} mac {rec['conditions']['mac_load']}", flush=True)
    tally.print()
    print("memory (MiB, peaks): " + json.dumps(rec["memory_mib"]), flush=True)


# ---- links ------------------------------------------------------------------------------


def cmd_links(args):
    """`agents` agents, each in its own project (`--project` in turn), loop: claim the
    project's next ready task, then `--links` links from it to other ready tasks of the
    project (kinds from `--kinds` in turn) with a note after each, unlink them all in
    reverse order with a note after each, and close it. Every write waits an exponential
    time first, of mean `agents / rate`, so the writes together arrive at about `rate` a
    second, independently (Poisson). No write is retried by the client: a Busy answer
    (exit 5) is what is left after the store's own conflict retries."""
    token = read_token(args.token)
    kinds = args.kinds.split(",")
    run_id = time.strftime("%Y%m%dT%H%M%S")
    tally, deadline = Tally(), time.time() + args.duration
    mean_gap = args.agents / args.rate

    def agent(i):
        rng = random.Random(f"{run_id}-{i}")
        p = args.project[i % len(args.project)]
        api = Api(args.server, token, f"{args.machine}:lk-{run_id[-6:]}-{i}")
        st, lst, _, _ = api.call("GET", "/ready", query={"project": p, "limit": 1000})
        targets = [t["id"] for t in lst["tasks"]]

        def write(op, method, path, body=None):
            time.sleep(rng.expovariate(1 / mean_gap))
            return timed(api, tally, op, method, path, body)

        while time.time() < deadline:
            code, b = write("claim", "POST", "/claims", {"project": p})
            if code != 0:
                continue
            task, tok = b["task"], b["token"]
            linked = []
            for k in range(args.links):
                to = rng.choice([t for t in targets if t != task])
                kind = kinds[k % len(kinds)]
                if write("link", "POST", f"/tasks/{task}/links", {"kind": kind, "to": to})[0] == 0:
                    linked.append((kind, to))
                write("note", "POST", f"/tasks/{task}/notes", {"kind": "progress", "body": text(rng, 12)})
            for kind, to in reversed(linked):
                write("unlink", "DELETE", f"/tasks/{task}/links/{kind}/{to}")
                write("note", "POST", f"/tasks/{task}/notes", {"kind": "progress", "body": text(rng, 12)})
            write("close", "POST", f"/tasks/{task}/close", {"outcome": "done", "token": tok, "report": "links"})

    with Monitor(args.pc_ssh) as mon:
        t0 = time.time()
        with cf.ThreadPoolExecutor(args.agents) as pool:
            list(pool.map(agent, range(args.agents)))
        t1 = time.time()
    ops = tally.summary()
    writes = sum(o["n"] for o in ops.values())
    link_ops = [ops[o] for o in ("link", "unlink") if o in ops]
    link_n = sum(o["n"] for o in link_ops)
    link_busy = sum(o["codes"].get(BUSY, 0) for o in link_ops)
    rec = {"kind": "links", "run": run_id, "label": args.label, "agents": args.agents,
           "target_rate": args.rate, "rate": writes / (t1 - t0), "kinds": args.kinds,
           "links_per_cycle": args.links, "start": t0, "end": t1, "conditions": mon.summary(),
           "link_writes": link_n, "link_busy": link_busy, "ops": ops}
    with open(args.out, "a") as f:
        f.write(json.dumps(rec) + "\n")
    print(f"links {args.label} [{run_id}]: {args.agents} agents, target {args.rate}/s, "
          f"achieved {rec['rate']:.2f} writes/s over {t1 - t0:.0f} s; link writes {link_n}, "
          f"Busy {link_busy} ({link_busy / max(1, link_n):.2%}); "
          f"load pc {rec['conditions']['pc_load']}", flush=True)
    tally.print()


# ---- serverlog --------------------------------------------------------------------------


COMMAND_OF = [
    ("GET", "/v1/ready", "ready"),
    ("GET", "/v1/tasks/", "show"),
    ("POST", "/v1/claims", "claim-next"),
    ("POST", "/claim", "claim"),
    ("POST", "/close", "close"),
    ("POST", "/release", "release"),
]


# ---- gaps -------------------------------------------------------------------------------


def server_times(log_path):
    """`latency_us` by request id, in ms, from musterd's JSON access log."""
    times = {}
    with open(log_path) as f:
        for line in f:
            try:
                fields = json.loads(line).get("fields", {})
            except ValueError:
                continue
            if fields.get("message") == "request" and fields.get("request_id"):
                times[fields["request_id"]] = int(fields["latency_us"]) / 1000
    return times


def cmd_gaps(args):
    """One client claims a ready task by id, writes a note on it and closes it with a report,
    sleeping `gap` ms before each of the three writes, `--cycles` times per gap. A note and a
    close's report write to full-text indexes; `--plain` leaves both out, so that claim and
    close write no indexed text."""
    token = read_token(args.token)
    gaps = [int(g) for g in args.gaps.split(",")]
    run_id = time.strftime("%Y%m%dT%H%M%S")
    agent = f"{args.machine}:gap-{run_id[-6:]}"
    api = Api(args.server, token, agent)
    ready = []
    for p in args.project:
        st, b, _, _ = api.call("GET", "/ready", query={"project": p, "limit": 1000})
        if st == 200:
            ready += [t["id"] for t in b["tasks"]]
    random.shuffle(ready)
    if len(ready) < args.cycles * len(gaps):
        raise SystemExit(f"only {len(ready)} ready tasks; {args.cycles * len(gaps)} needed")
    ops = ("claim", "close") if args.plain else ("claim", "note", "close")
    groups = []
    with open(args.out, "a") as f:
        for gap in gaps:
            writes, refused = [], 0  # (op, seconds, exit code, request id)

            def write(op, path, body):
                time.sleep(gap / 1000)
                st, b, s, rid = api.call("POST", path, body)
                writes.append((op, s, exit_code_of(st, b), rid))
                return st, b

            with Monitor(args.pc_ssh) as mon:
                t0 = time.time()
                for _ in range(args.cycles):
                    tid = ready.pop()
                    st, b = write("claim", f"/tasks/{tid}/claim", {})
                    tok = (b or {}).get("token")
                    if tok is None:
                        refused += 1
                        continue
                    if not args.plain:
                        write("note", f"/tasks/{tid}/notes", {"kind": "progress", "body": "gap probe"})
                    close = {"outcome": "done", "token": tok}
                    if not args.plain:
                        close["report"] = "gap probe"
                    write("close", f"/tasks/{tid}/close", close)
                t1 = time.time()
            rec = {"kind": "gaps", "run": run_id, "gap_ms": gap, "plain": args.plain,
                   "agent": agent, "server": args.server, "start": t0, "end": t1,
                   "conditions": mon.summary(), "claims_refused": refused,
                   "writes": [{"op": op, "s": s, "code": rc, "request_id": rid}
                              for op, s, rc, rid in writes]}
            f.write(json.dumps(rec) + "\n")
            f.flush()
            groups.append(rec)
    # The access log is read once every request is in it: it is written as each answer goes.
    srv = server_times(args.server_log) if args.server_log else {}
    for rec in groups:
        cond = rec["conditions"]
        flag = "  DIRTY (CI job seen)" if cond["dirty"] else ""
        print(f"gap {rec['gap_ms']} ms: load mac {cond['mac_load']} pc {cond['pc_load']}, "
              f"{rec['claims_refused']} claims refused{flag}", flush=True)
        for op in (*ops, "all"):
            ok = [w for w in rec["writes"] if w["code"] == 0 and op in ("all", w["op"])]
            if not ok:
                continue
            client = stats_ms([w["s"] for w in ok])
            line = fmt_row(f"  {op} client", client)
            served = sorted(srv[w["request_id"]] for w in ok if w["request_id"] in srv)
            if served:
                s = {"n": len(served), "p50": pct(served, 50), "p95": pct(served, 95),
                     "p99": pct(served, 99), "max": served[-1]}
                slow = sum(x > 100 for x in served), sum(x > 300 for x in served)
                line += "\n" + fmt_row(f"  {op} server", s, f"  >100 ms {slow[0]}  >300 ms {slow[1]}")
            print(line, flush=True)


def command_of(method, path):
    for m, frag, name in COMMAND_OF:
        if method != m:
            continue
        if frag.startswith("/v1/") and (path == frag or (frag.endswith("/") and path.startswith(frag)
                                                         and "/" not in path[len(frag):])):
            return name
        if not frag.startswith("/v1/") and path.endswith(frag):
            return name
    return None


def cmd_serverlog(args):
    """Reads musterd's JSON access log lines and groups `latency_us` by command and by agent
    prefix (each measure/contend run uses its own agent names)."""
    groups = {}
    for line in open(args.log):
        try:
            rec = json.loads(line)
        except ValueError:
            continue
        fields = rec.get("fields", {})
        if fields.get("message") != "request":
            continue
        agent = fields.get("agent") or ""
        if args.agent_prefix and not agent.startswith(args.agent_prefix):
            continue
        cmd = command_of(fields.get("method"), fields.get("path", ""))
        if cmd is None or not (200 <= int(fields.get("status", 0)) < 300):
            continue
        # One group per run's agent (without the worker suffix) and command.
        base = agent.rsplit("-w", 1)[0] if "-c" in agent else agent
        groups.setdefault((base, cmd), []).append(int(fields["latency_us"]) / 1e6)
    for (agent, cmd), v in sorted(groups.items()):
        if len(v) >= args.min:
            print(fmt_row(f"{cmd} [{agent}]", stats_ms(v)))
    if args.json:
        with open(args.json, "w") as f:
            json.dump({f"{a}|{c}": stats_ms(v) for (a, c), v in groups.items()}, f, indent=1)


# ---- report -----------------------------------------------------------------------------


def cmd_report(args):
    for path in args.files:
        for line in open(path):
            rec = json.loads(line)
            cond = rec["conditions"]
            flag = " DIRTY" if cond.get("dirty") else ""
            if rec["kind"] == "measure":
                print(fmt_row(f"{rec['command']} via {rec['via']}", rec["stats_ok_ms"],
                              f"  {rec['exit_codes']}  pc {cond['pc_load']}{flag}  [{rec['run']}]"))
            elif rec["kind"] == "gaps":
                ok = [w["s"] for w in rec["writes"] if w["code"] == 0]
                print(fmt_row(f"writes, gap {rec['gap_ms']} ms{' plain' if rec['plain'] else ''}",
                              stats_ms(ok), f"  pc {cond['pc_load']}{flag}  [{rec['run']}]"))
            else:
                print(fmt_row(f"claim --next x{rec['claimers']} {rec['via']}", rec["stats_all_ms"],
                              f"  {rec['exit_codes']} >1s {rec['over_1s']}  pc {cond['pc_load']}{flag}"
                              f"  [{rec['run']}]"))


# ---- main -------------------------------------------------------------------------------


def check_target(args):
    """Refuse a run that could write to the deployment: the deployment's port without
    `--allow-deployment-port`, or CLI calls whose config names another server than
    `--server` (the CLI reads its server from `--config-home`, not from `--server`)."""
    port = urllib.parse.urlsplit(args.server).port or 80
    if port == DEPLOYMENT_PORT and not args.allow_deployment_port:
        raise SystemExit(f"{args.server} is on the deployment's port, {DEPLOYMENT_PORT}; "
                         "run against a throwaway server, or pass --allow-deployment-port")
    vias = getattr(args, "via", "").split(",")
    if args.cmd in ("measure", "contend") and "cli" in vias:
        if not args.config_home:
            raise SystemExit("--config-home is required for CLI runs: the CLI reads its "
                             "server from <config-home>/muster/config.toml")
        path = os.path.join(args.config_home, "muster", "config.toml")
        try:
            with open(path, "rb") as f:
                configured = tomllib.load(f).get("server")
        except (OSError, tomllib.TOMLDecodeError) as e:
            raise SystemExit(f"can't read the CLI's server from {path}: {e}")
        if not isinstance(configured, str) or configured.rstrip("/") != args.server.rstrip("/"):
            raise SystemExit(f"{path} names server {configured!r}, not --server {args.server}")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)

    def common(p):
        p.add_argument("--server", required=True, help="http://host:port, as config.toml's")
        p.add_argument("--token", required=True, help="the machine token file")
        p.add_argument("--machine", required=True, help="the token's machine name")
        p.add_argument("--allow-deployment-port", action="store_true",
                       help=f"allow a --server on port {DEPLOYMENT_PORT}, the deployment's")

    p = sub.add_parser("seed")
    common(p)
    p.add_argument("--prefix", default="lt")
    p.add_argument("--first", type=int, default=1)
    p.add_argument("--projects", type=int, default=50, help="N4: 50")
    p.add_argument("--tasks", type=int, default=10000, help="per project; N4: 10,000")
    p.add_argument("--open-fraction", type=float, default=0.05, help="tasks left open")
    p.add_argument("--workers", type=int, default=16)
    p.add_argument("--busy-retries", type=int, default=8,
                   help="retries of a link or note write answered Busy (0: none)")
    p.set_defaults(func=cmd_seed)

    def runs(p):
        common(p)
        p.add_argument("--project", action="append", required=True,
                       help="the measured project (repeat to draw tasks from several)")
        p.add_argument("--muster", default="muster", help="the muster CLI to time")
        p.add_argument("--config-home", help="XDG_CONFIG_HOME holding muster/config.toml and token")
        p.add_argument("--pc-ssh", help="user@host of the server, to sample its load and CI jobs; "
                       "`local` when this is the server host")
        p.add_argument("--out", default="latency-samples.jsonl")

    p = sub.add_parser("measure")
    runs(p)
    p.add_argument("--commands", default="ready,show,claim,close")
    p.add_argument("--via", default="http,cli")
    p.add_argument("--samples", type=int, default=1000)
    p.add_argument("--warmup", type=int, default=50)
    p.add_argument("--ready-limit", type=int, default=20,
                   help="the page `ready` and `ready-all` ask for; the CLI's default is 20")
    p.set_defaults(func=cmd_measure)

    p = sub.add_parser("contend")
    runs(p)
    p.add_argument("--claimers", default="1,2,5")
    p.add_argument("--claims", type=int, default=500, help="claims per claimer count, in all")
    p.add_argument("--via", default="cli", choices=("cli", "http"))
    p.set_defaults(func=cmd_contend)

    def loadrun(p):
        common(p)
        p.add_argument("--project", action="append", required=True,
                       help="a project to work in (repeat for each)")
        p.add_argument("--pc-ssh", help="user@host of the server, to sample its load and CI jobs; "
                       "`local` when this is the server host")
        p.add_argument("--duration", type=float, default=600, help="seconds")
        p.add_argument("--label", default="")
        p.add_argument("--out", default="latency-samples.jsonl")

    p = sub.add_parser("mixed")
    loadrun(p)
    p.add_argument("--clients", type=int, default=8)
    p.add_argument("--mix", default=MIX, help="op=weight,...; ops: ready, show, list, list-all, "
                   "claim-close, note, search (one project), search-all")
    p.add_argument("--think", type=float, default=0.0, help="mean seconds between a client's ops")
    p.add_argument("--tasks", type=int, default=10000, help="tasks per project, for show and note")
    p.add_argument("--cgroup", action="append",
                   help="NAME=PATH of a cgroup v2 directory to sample (under /sys/fs/cgroup "
                   "when relative); run on the server host")
    p.set_defaults(func=cmd_mixed)

    p = sub.add_parser("links")
    loadrun(p)
    p.add_argument("--agents", type=int, default=8)
    p.add_argument("--rate", type=float, default=5.0, help="writes per second, all agents together")
    p.add_argument("--links", type=int, default=2, help="links per claimed task")
    p.add_argument("--kinds", default="relates_to,blocks", help="link kinds, used in turn")
    p.set_defaults(func=cmd_links)

    p = sub.add_parser("gaps")
    runs(p)
    p.add_argument("--gaps", default="0,50,100,200,500,1000,5000",
                   help="the idle gaps before each write, in ms")
    p.add_argument("--cycles", type=int, default=40,
                   help="claim-note-close cycles per gap; each closes a ready task")
    p.add_argument("--plain", action="store_true",
                   help="no note and no report: writes that touch no full-text index")
    p.add_argument("--server-log",
                   help="musterd's access log, to give each write's server time beside the "
                        "client's (run on the server host)")
    p.set_defaults(func=cmd_gaps)

    p = sub.add_parser("serverlog")
    p.add_argument("log")
    p.add_argument("--agent-prefix", default="")
    p.add_argument("--min", type=int, default=20)
    p.add_argument("--json")
    p.set_defaults(func=cmd_serverlog)

    p = sub.add_parser("report")
    p.add_argument("files", nargs="+")
    p.set_defaults(func=cmd_report)

    args = ap.parse_args()
    if hasattr(args, "server"):
        check_target(args)
    args.func(args)


if __name__ == "__main__":
    main()
