#!/usr/bin/env python3
"""Client-side latency of `musterd`, for Gate 1 (N2, N3) and Phase 4's load test.

Standard library only. Subcommands:

  seed       fill a test database through the HTTP API to N4's scale (or a fraction of it)
  measure    time `ready`, `show`, claim and close from the client, by the HTTP request
             alone and by the real `muster` CLI process, and print p50/p95/p99/max
  contend    1..N claimers racing `claim --next` on one project's ready set (issues #90
             and #94): latency, the Busy (exit 5) rate and attempts over the CLI's 1 s
  serverlog  musterd's own per-request time from its access log (`latency_us`), by
             command, for the agents a run used: a lower bound on the client's time
  report     percentiles from the samples files `measure` and `contend` write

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

CLI_VERSION = "0.1.0"
BUSY, UNREACHABLE = 5, 6
# The deployment's `musterd` port (docs/topology.md, "Addresses and ports"): `seed`,
# `measure` and `contend` write, so they refuse it unless told otherwise.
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
            st, lst, _, _ = api.call("GET", "/tasks", query={"project": p})
            self.any += [t["id"] for t in lst["tasks"]]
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


# ---- serverlog --------------------------------------------------------------------------


COMMAND_OF = [
    ("GET", "/v1/ready", "ready"),
    ("GET", "/v1/tasks/", "show"),
    ("POST", "/v1/claims", "claim-next"),
    ("POST", "/claim", "claim"),
    ("POST", "/close", "close"),
    ("POST", "/release", "release"),
]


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
