#!/usr/bin/env python3
"""Check a Rex build against what rex-agent relies on, on a scratch server (GitHub #1000).

  python3 -I -B rex_compat.py fetch preview|snapshot|stable|VERSION DIR
        download that build of Rex's Debian package, check its signature chain, and unpack it
        in DIR without installing it; prints the path of its `rex`
  python3 -I -B rex_compat.py run --rex PATH [--from PATH] [--rex-agent PATH] [--only CHECK]...
        run the checks on the `rex` at PATH; with --from, also the upgrade from that older `rex`
        (a new CLI against the old server, the old server's saved sessions under the new one,
        and back); with --rex-agent, on another copy of rex-agent than this checkout's

Everything runs in a new folder under $TMPDIR with its own HOME, XDG_RUNTIME_DIR and server; the
worker is a stub `claude`, and `muster` and `agy` are stubs too. The run stops before the first
check unless the server's socket and a pane's HOME are both inside that folder, so it can't reach
the user's own Rex, rex-agent runs or Muster. README.md beside this file says what each check
covers and records the results.

Exit status: 0 when every check passed, 1 when one failed, 2 when the run couldn't be made.
"""

import argparse
import concurrent.futures
import contextlib
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

HERE = os.path.dirname(os.path.realpath(__file__))
REX_AGENT = os.path.join(os.path.dirname(HERE), "rex-agent")
LUA = [os.path.join(os.path.dirname(HERE), "rex", "agents.lua"),
       os.path.join(HERE, "..", "..", "..", "deploy", "rex", "muster.lua")]
APT = "https://pkgs.superlogical.com/rex/apt"
KEYRING = "/etc/apt/keyrings/rex-archive-keyring.gpg"
CHANNELS = ("preview", "snapshot", "stable")
STATUS_TIMEOUT = 8  # what deploy/rex/muster.lua gives `rex-agent status`
SETTLE = 3          # seconds past a timeout: Rex sends SIGKILL two seconds after SIGTERM
STOPPING = threading.Event()  # the run was interrupted: checks end at their next command


# ---------------------------------------------------------------- fetch

def parse_packages(text, name="rex"):
    """The stanzas of package NAME in an apt Packages file, as dicts."""
    out = []
    for stanza in text.split("\n\n"):
        p = dict(line.split(": ", 1) for line in stanza.splitlines()
                 if ": " in line and not line.startswith(" "))
        if p.get("Package") == name:
            out.append(p)
    return out


def release_sha256(release, path):
    """The SHA-256 a Release file gives for PATH, or None."""
    section = release.partition("\nSHA256:")[2]
    for line in section.splitlines()[1:]:
        if not line.startswith(" "):
            break
        parts = line.split()
        if len(parts) == 3 and parts[2] == path:
            return parts[0]
    return None


def newest(packages):
    best = packages[0]
    for p in packages[1:]:
        if subprocess.run(["dpkg", "--compare-versions", p["Version"], "gt",
                           best["Version"]]).returncode == 0:
            best = p
    return best


def get(url):
    with urllib.request.urlopen(url, timeout=60) as r:
        return r.read()


def fetch(what, dest):
    """Unpack a Rex build in DEST. The chain is apt's own: the signed InRelease names the hash of
    Packages, which names the hash of the package."""
    if os.path.exists(dest) and os.listdir(dest):
        raise SystemExit("rex_compat: %s isn't empty" % dest)
    arch = subprocess.run(["dpkg", "--print-architecture"], capture_output=True, text=True,
                          check=True).stdout.strip()
    index = "main/binary-%s/Packages" % arch
    for channel in [what] if what in CHANNELS else CHANNELS:
        signed = get("%s/dists/%s/InRelease" % (APT, channel))
        p = subprocess.run(["gpgv", "--keyring", KEYRING, "--output", "-", "-"], input=signed,
                           capture_output=True)
        if p.returncode != 0:
            raise SystemExit("rex_compat: bad signature on %s: %s" % (channel, p.stderr.decode()))
        packages = get("%s/dists/%s/%s" % (APT, channel, index))
        if hashlib.sha256(packages).hexdigest() != release_sha256(p.stdout.decode(), index):
            raise SystemExit("rex_compat: %s's Packages doesn't match its Release" % channel)
        found = parse_packages(packages.decode())
        if what not in CHANNELS:
            found = [x for x in found if x["Version"] == what]
        if found:
            break
    else:
        raise SystemExit("rex_compat: no rex %s in %s" % (what, ", ".join(CHANNELS)))
    pkg = newest(found)
    deb = get("%s/%s" % (APT, pkg["Filename"]))
    if hashlib.sha256(deb).hexdigest() != pkg["SHA256"]:
        raise SystemExit("rex_compat: %s doesn't match its hash" % pkg["Filename"])
    os.makedirs(dest, exist_ok=True)
    path = os.path.join(dest, "rex.deb")
    with open(path, "wb") as f:
        f.write(deb)
    subprocess.run(["dpkg-deb", "-x", path, dest], check=True)
    os.unlink(path)
    return os.path.join(dest, "usr", "bin", "rex")


# ---------------------------------------------------------------- stubs

# Stands in for Claude Code: reports its state to Rex (OSC 7501), runs the SessionStart and
# UserPromptSubmit hooks rex-agent gave it, then logs each line typed into its pane.
CLAUDE = r'''#!/usr/bin/env python3
import json, os, subprocess, sys, time, uuid
if "--version" in sys.argv:
    print("2.1.400 (Claude Code)"); sys.exit()
argv = sys.argv[1:]
sid = argv[argv.index("--resume") + 1] if "--resume" in argv else str(uuid.uuid4())
log = lambda **kw: open(os.environ["HOME"] + "/claude.log", "a").write(json.dumps(kw) + "\n")
status = lambda s: (sys.stdout.write("\x1b]7501;state=%s:app=claude-code\x1b\\" % s), sys.stdout.flush())
log(event="start", resumed="--resume" in argv, sid=sid, task=os.environ.get("MUSTER_TASK"),
    token="OSC7577_TOKEN" in os.environ, block=os.environ.get("REX_BLOCK"),
    name=argv[argv.index("-n") + 1], cwd=os.getcwd())
status("working")
time.sleep(1)  # spawn writes meta.json's pane after the pane starts
hooks = json.loads(argv[argv.index("--settings") + 1])["hooks"]
for event in ("SessionStart", "UserPromptSubmit"):
    data = json.dumps({"session_id": sid, "hook_event_name": event, "cwd": os.getcwd(),
                       "source": "resume" if "--resume" in argv else "startup", "prompt": "x"})
    for h in hooks[event]:
        for c in h["hooks"]:
            subprocess.run(c["command"], shell=True, input=data, text=True, stdout=subprocess.DEVNULL)
log(event="hooked", name=argv[argv.index("-n") + 1])
for line in sys.stdin:
    log(event="input", text=line)
    if "report-done" in line:
        status("done")
    if "leave-now" in line:
        break
'''

# Answers every call rex-agent makes about a claim as a server that still holds it.
MUSTER = r'''#!/usr/bin/env python3
import json, os, sys, time
open(os.environ["HOME"] + "/muster.log", "a").write(json.dumps(sys.argv[1:]) + "\n")
print(json.dumps({"lease_until": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 900))}))
'''

AGY = "#!/bin/sh\nexec sleep 600\n"

# Starts a child as MODE says, writes its pid, and holds on: what an init.lua command that has
# started something looks like to Rex. `group` leaves the child in the command's process group,
# `session` gives it its own (start_new_session, as rex-agent starts every helper).
SPROUT = r'''import os, subprocess, sys, time
mode, pidfile, hold = sys.argv[1:]
null = subprocess.DEVNULL
p = subprocess.Popen(["sleep", "300"], start_new_session=mode == "session", stdin=null, stdout=null, stderr=null)
open(pidfile, "w").write("%d %d" % (p.pid, os.getpid()))
time.sleep(float(hold))
'''

INIT = r'''
local agents = require("agents")
agents.debian = nil
agents.rex = "rex"
require("muster")
local HOME = os.getenv("HOME")
rex.action{ name = "compat_exec", title = "compat_exec", run = function(ctx, a)
  local r = rex.exec({ "python3", HOME .. "/sprout.py", a.mode, a.pid, tostring(a.hold) },
                     { timeout = tonumber(a.timeout) })
  return { timed_out = r and r.timed_out or false }
end }
rex.action{ name = "compat_start", title = "compat_start", run = function(ctx, a)
  local h = rex.exec.start({ "python3", HOME .. "/sprout.py", a.mode, a.pid, tostring(a.hold) },
                           { detach = a.detach == "yes" })
  h:wait(1)
  return { timed_out = false }
end }
rex.action{ name = "compat_status", title = "compat_status", run = function(ctx, a)
  local r = rex.exec({ HOME .. "/.local/bin/rex-agent", "status", "--json" },
                     { env = { MUSTER_AGENT = false, MUSTER_TASK = false, MUSTER_TOKEN = false,
                               MUSTER_PROJECT = false }, timeout = STATUS_TIMEOUT })
  return { timed_out = r and r.timed_out or false, ok = r and r.ok or false }
end }
'''.replace("STATUS_TIMEOUT", str(STATUS_TIMEOUT))
# agents.lua sets the trust rule; this takes it away again.
NO_TRUST = '\nrex.set("resume.trust.rex-agent", false)\n'


# ---------------------------------------------------------------- the scratch machine

class Failed(Exception):
    """A check's expectation didn't hold."""


class Unsafe(Exception):
    """The scratch server or its panes aren't confined to the scratch folder."""


def alive(pid):
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    # A zombie still answers: it is ours to reap only when we started it.
    p = subprocess.run(["ps", "-p", str(pid), "-o", "stat="], capture_output=True, text=True)
    return not p.stdout.strip().startswith("Z") and bool(p.stdout.strip())


def wait_for(test, timeout, every=0.2):
    """TEST's first true value within TIMEOUT seconds, else its last."""
    end = time.time() + timeout
    while True:
        got = test()
        if got or time.time() > end:
            return got
        time.sleep(every)


def inside(path, root):
    return os.path.realpath(path).startswith(os.path.realpath(root) + os.sep)


def scratch_env(root):
    """The whole environment of everything the check starts: nothing is inherited, so no MUSTER_*,
    REX_* or CLAUDE_* variable of the caller, nor its session bus, gets in."""
    home = os.path.join(root, "home")
    return {"HOME": home, "XDG_RUNTIME_DIR": os.path.join(root, "run"), "LANG": "C.UTF-8",
            "TMPDIR": os.path.join(root, "tmp"), "REX_AGENT_AUTO_TRUST": "0",
            "PATH": "%s:/usr/local/bin:/usr/bin:/bin" % os.path.join(root, "bin")}


class Scratch:
    def __init__(self, rex, rex_agent=REX_AGENT):
        self.root = os.path.realpath(tempfile.mkdtemp(prefix="rexc-"))
        self.env = scratch_env(self.root)
        self.home = self.env["HOME"]
        self.runs = os.path.join(self.home, ".claude", "rex-agent", "runs")
        self.agent = os.path.join(self.home, ".local", "bin", "rex-agent")
        self.config = os.path.join(self.home, ".config", "rex")
        self.server = None
        self.closing = False
        self.agy = "compat-agy-" + os.path.basename(self.root)[5:]
        # Where rex-agent puts that worker's hooks, outside the scratch folder.
        self.agy_hooks = os.path.join(os.path.realpath("/var/tmp"), "zzz-rex-agent-hooks-%d" % os.getuid(),
                                      self.agy)
        self.pids = []  # what the probes started, killed at the end if a check left it
        for d in ("run", "bin", "tmp", "home/.config/rex", "home/.local/bin", "home/.local/lib/rex-agent",
                  "home/.gemini/config", "home/work"):
            os.makedirs(os.path.join(self.root, d), mode=0o700)
        shutil.copy(rex_agent, self.agent)
        os.chmod(self.agent, 0o755)
        real_agent = os.path.realpath(rex_agent)
        for mod in (os.path.join(os.path.dirname(real_agent), "rex_agent.py"),
                    os.path.normpath(os.path.join(os.path.dirname(real_agent), "..", "lib", "rex-agent",
                                                  "rex_agent.py"))):
            if os.path.isfile(mod):
                dst = os.path.join(self.home, ".local", "lib", "rex-agent", "rex_agent.py")
                shutil.copy(mod, dst)
                os.chmod(dst, 0o644)
                break
        for f in LUA:
            shutil.copy(f, self.config)
        for name, text in (("claude", CLAUDE), ("muster", MUSTER), ("agy", AGY)):
            self.write(os.path.join("bin", name), text, 0o755)
        self.write("home/sprout.py", SPROUT)
        self.write_config(trust=True)
        # Rex runs a pane's command in the login shell's environment, whose /etc/profile may set
        # PATH again: the installed rex would then come before the one under test.
        for f in (".profile", ".bash_profile", ".zshenv", ".zprofile"):
            self.write("home/" + f, 'export PATH="%s"\n' % self.env["PATH"])
        self.use(rex)

    def write(self, rel, text, mode=0o644):
        path = os.path.join(self.root, rel)
        with open(path, "w") as f:
            f.write(text)
        os.chmod(path, mode)
        return path

    def write_config(self, trust):
        self.write("home/.config/rex/init.lua", INIT + ("" if trust else NO_TRUST))

    def use(self, rex):
        """Make REX the `rex` on PATH, as an upgrade of the package would."""
        self.binary = os.path.realpath(rex)
        link = os.path.join(self.root, "bin", "rex")
        with contextlib.suppress(FileNotFoundError):
            os.unlink(link)
        os.symlink(self.binary, link)

    def run(self, *argv, env=None, timeout=60):
        if STOPPING.is_set() and not self.closing:
            raise Failed("interrupted")
        end = time.time() + timeout
        with subprocess.Popen(argv, env=dict(self.env, **(env or {})), cwd=self.home, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as p:
            while True:
                try:
                    out, err = p.communicate(timeout=0.5)
                    return subprocess.CompletedProcess(argv, p.returncode, out, err)
                except subprocess.TimeoutExpired:
                    if STOPPING.is_set() and not self.closing:
                        p.kill()
                        raise Failed("interrupted")
                    if time.time() > end:
                        p.kill()
                        raise subprocess.TimeoutExpired(argv, timeout)

    def rex(self, *args, autostart=False, **kw):
        return self.run(self.binary, *([] if autostart else ["--autostart=false"]), *args, **kw)

    def json(self, *args, **kw):
        p = self.rex(*args, **kw)
        if p.returncode != 0:
            raise Failed("rex %s: exit %d: %s" % (" ".join(args[:3]), p.returncode, p.stderr.strip()))
        return json.loads(p.stdout)

    def rex_agent(self, *args, **kw):
        p = self.run(sys.executable, self.agent, *args, **kw)
        if p.returncode != 0:
            raise Failed("rex-agent %s: exit %d: %s" % (" ".join(args[:2]), p.returncode,
                                                       (p.stderr or p.stdout).strip()[-400:]))
        return p.stdout

    def do(self, action, **args):
        out = self.rex("do", action, *["%s=%s" % kv for kv in args.items()])
        if out.returncode != 0:
            raise Failed("rex do %s: %s" % (action, out.stderr.strip()))
        return json.loads(out.stdout or "null")

    # -- the server

    def start(self):
        log = open(os.path.join(self.root, "server.log"), "a")
        self.server = subprocess.Popen([self.binary, "server", "run"], env=self.env, cwd=self.home,
                                       stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                       start_new_session=True)
        if not wait_for(lambda: self.rex("whoami", "--json").returncode == 0, 20):
            raise Failed("the server didn't answer; see its log:\n" + self.tail("server.log"))
        self.confined()

    def confined(self):
        who = self.json("whoami", "--json")
        sock = who["endpoint"].partition("://")[2]
        if not inside(sock, self.root):
            raise Unsafe("the server listens on %s, outside %s" % (who["endpoint"], self.root))
        return who

    def confined_pane(self, session):
        out = os.path.join(self.root, "pane-env")
        self.json("run", "-s", session, "--focus=false", "--json", "--", "sh", "-c",
                  "env > %s.new && rex version >> %s.new && mv %s.new %s" % (out, out, out, out))
        if not wait_for(lambda: os.path.exists(out), 15):
            raise Unsafe("a pane didn't report its environment")
        with open(out) as f:
            text = f.read()
        env = dict(line.split("=", 1) for line in text.splitlines() if "=" in line)
        for k in ("HOME", "XDG_RUNTIME_DIR"):
            if env.get(k) != self.env[k]:
                raise Unsafe("a pane has %s=%s, outside %s" % (k, env.get(k), self.root))
        return env

    def stop(self, how="stop"):
        """End the server: `stop` as `rex server stop` does it, `kill` as a crash would."""
        if how == "kill":
            os.kill(self.confined()["pid"], signal.SIGKILL)
        else:
            self.rex("server", "stop")
        if self.server:
            self.server.wait(timeout=20)
            self.server = None
        wait_for(lambda: self.rex("whoami", "--json").returncode != 0, 10)

    def tail(self, name, n=8):
        with contextlib.suppress(OSError):
            return "\n".join(open(os.path.join(self.root, name)).read().splitlines()[-n:])
        return ""

    # -- workers

    def session(self):
        got = [s for s in self.json("session", "ls", "--json")["sessions"] if s["label"] == "compat"]
        if got:
            return got[0]["session_id"]
        return self.json("new", "compat", "-c", self.home, "--json")["session_id"]

    def meta(self, name):
        with open(os.path.join(self.runs, name, "meta.json")) as f:
            return json.load(f)

    def claim(self, name):
        with open(os.path.join(self.runs, name, "muster.json")) as f:
            return json.load(f)

    def log(self, event, name=None):
        with contextlib.suppress(OSError), open(os.path.join(self.home, "claude.log")) as f:
            rows = [json.loads(x) for x in f]
            return [r for r in rows if r["event"] == event and (name is None or r["name"] == name)]
        return []

    def spawn(self, name, claim=True):
        """A worker started by the real `rex-agent spawn`, past its first prompt hook, holding a
        claim on a task the stub `muster` knows."""
        self.rex_agent("spawn", "--name", name, "--session", self.session(), "--cwd",
                       os.path.join(self.home, "work"), "--no-push", "a throwaway worker")
        if not wait_for(lambda: self.meta(name).get("claude_session_id") and self.log("hooked", name), 20):
            raise Failed("%s's hooks never ran" % name)
        if claim:
            self.write_run(name, "muster.json", {
                "task": "compat-1", "token": "not-a-token", "agent": "scratch:" + name,
                "lease": "15m", "lease_until": "2099-01-01T00:00:00Z",
                "muster_bin": os.path.join(self.root, "bin", "muster")})

    def write_run(self, name, file, data):
        os.makedirs(os.path.join(self.runs, name), exist_ok=True)
        self.write(os.path.join("home/.claude/rex-agent/runs", name, file), json.dumps(data), 0o600)

    def keeper(self, name):
        """The pid of NAME's running lease keeper, or None."""
        try:
            with open(os.path.join(self.runs, name, "lease-keeper.pid")) as f:
                pid = int(f.read())
        except (OSError, ValueError):
            return None
        return pid if alive(pid) else None

    def stop_keeper(self, name):
        pid = self.keeper(name)
        if pid:
            os.kill(pid, signal.SIGTERM)
            wait_for(lambda: not alive(pid), 5)

    def status(self, **kw):
        return {w["name"]: w for w in json.loads(self.rex_agent("status", "--json", **kw))}

    # -- the end

    def leftovers(self):
        """The pids still running in this scratch environment (Linux only; else [])."""
        mark, out = ("XDG_RUNTIME_DIR=" + self.env["XDG_RUNTIME_DIR"]).encode(), []
        for pid in filter(str.isdigit, os.listdir("/proc") if os.path.isdir("/proc") else []):
            with contextlib.suppress(OSError), open("/proc/%s/environ" % pid, "rb") as f:
                if mark in f.read().split(b"\0") and alive(int(pid)):
                    out.append(int(pid))
        return out

    def close(self, keep=False):
        self.closing = True
        for name in os.listdir(self.runs) if os.path.isdir(self.runs) else []:
            pid = self.keeper(name)
            if pid:
                self.pids.append(pid)
        for pid in self.pids:
            if alive(pid):
                os.kill(pid, signal.SIGTERM)
        with contextlib.suppress(Exception):
            if self.rex("whoami", "--json").returncode == 0:
                self.confined()
                self.rex("server", "stop", "--discard")
        if self.server:
            try:
                self.server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.server.kill()
        # Any other helper rex-agent started here, such as a second lease keeper that would have
        # left at its next turn: its pid is ours, known by this scratch folder in its environment.
        wait_for(lambda: not self.leftovers(), 3)
        for pid in self.leftovers():
            with contextlib.suppress(OSError):
                os.kill(pid, signal.SIGTERM)
        left = wait_for(lambda: not self.leftovers(), 5) or self.leftovers()
        if not keep:
            shutil.rmtree(self.root, ignore_errors=True)
            shutil.rmtree(self.agy_hooks, ignore_errors=True)  # an interrupted check didn't close its worker
        return [] if left is True else left


# ---------------------------------------------------------------- the checks
#
# Each takes the Scratch and a `note` function, and raises Failed when Rex or rex-agent doesn't
# do what rex-agent relies on. A note records what was seen where there is nothing to pass or fail.

def expect(ok, what):
    if not ok:
        raise Failed(what)


def check_config(s, note):
    """init.lua with agents.lua, muster.lua and the trust rule loads, and agents_list, which reads
    every session of the server, finds the worker's pane."""
    p = s.rex("config", "check")
    expect(p.returncode == 0, "rex config check: " + (p.stderr or p.stdout).strip())
    s.spawn("cfg", claim=False)
    text = wait_for(lambda: next((t for t in [s.do("agents_list")] if "cfg" in str(t)), None), 10)
    expect(text, "agents_list doesn't name the worker's pane: %r" % s.do("agents_list"))
    note("agents_list: %s" % text.strip())


def check_cli(s, note):
    """Every `rex` command rex-agent runs, with the output and exit statuses it reads."""
    ses = s.session()
    ls = s.json("ls", "--json")["sessions"]
    expect(ses in [x["session_id"] for x in ls], "`rex ls` doesn't list the session")
    events = os.path.join(s.root, "events.jsonl")
    with open(events, "w") as f:
        feed = subprocess.Popen([s.binary, "events", "-s", ses, "--json"], env=s.env, stdout=f,
                                stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL)
    try:
        time.sleep(1)
        script = s.write("bin/claude-cli", "#!/bin/sh\nexec claude -n cli --settings "
                         """'{"hooks":{"SessionStart":[],"UserPromptSubmit":[]}}'\n""", 0o755)
        new = s.json("window", "new", "-s", ses, "cli", "-c", s.home, "--focus=false", "--json",
                     "--", script)
        block, window = new["block_ids"][0], new["window_id"]
        wins = {w["window_id"]: w["label"] for w in s.json("window", "ls", "-s", ses, "--json")["windows"]}
        expect(wins.get(window) == "cli", "`window ls` doesn't give the tab its label")
        blocks = {b["block_id"]: b["window_id"] for b in s.json("block", "ls", "-s", ses, "--json")["blocks"]}
        expect(blocks.get(block) == window, "`block ls` doesn't put the pane in its tab")
        call = lambda method: s.json("block", "call", "-s", ses, "-b", block, method)
        expect(wait_for(lambda: s.log("start", "cli"), 10), "the pane's command didn't start")
        info = call("process")
        expect(info.get("child") and (info.get("foreground") or {}).get("name"),
               "`process` lacks child or foreground: %s" % info)
        root = wait_for(lambda: [r for r in call("program_status").get("records") or []
                                 if not r.get("id") and r.get("state") == "working"], 5)
        expect(root, "`program_status` lacks the root record")
        time.sleep(1.5)
        # rex-agent's paste_into_pane: one bracketed paste, then Enter.
        sent = s.rex("send", "-s", ses, "-b", block, "\x1b[200~report-done é\x1b[201~")
        expect(sent.returncode == 0, "`rex send` failed: " + sent.stderr.strip())
        expect(s.rex("send-key", "-s", ses, "-b", block, "enter").returncode == 0, "`send-key` failed")
        expect(wait_for(lambda: any("report-done é" in r["text"] for r in s.log("input")), 10),
               "the paste didn't arrive as one line: %s" % s.log("input"))
        cap = s.rex("capture", "-s", ses, "-b", block, "--trim")
        expect(cap.returncode == 0 and "report-done" in cap.stdout, "`capture --trim` lacks the text")
        if "--submit" in s.rex("send", "--help").stdout:
            s.rex("send", "--submit", "-s", ses, "-b", block, "one-input")
            ok = wait_for(lambda: any("one-input" in r["text"] for r in s.log("input")), 5)
            note("`rex send --submit`: %s" % ("arrived" if ok else "did not arrive"))
        else:
            note("`rex send --submit`: not in this build")
        half = s.json("split", "-s", ses, "-b", block, "--split=right", "--label", "half", "-c", s.home,
                      "--focus=false", "--json", "--", "sleep", "60")["block_ids"][0]
        expect(s.rex("block", "close", "-s", ses, half).returncode == 0, "`block close` failed")
        s.rex("send", "-s", ses, "-b", block, "leave-now\r")
        gone = wait_for(lambda: s.rex("block", "call", "-s", ses, "-b", block, "process").returncode
                        or not call("process").get("child"), 10)
        expect(gone, "the pane's program ended, but `process` still has a child")
        other = s.json("window", "new", "-s", ses, "bye", "--focus=false", "--json", "--", "sleep", "60")
        expect(s.rex("window", "close", "-s", ses, other["window_id"]).returncode == 0, "`window close` failed")
        # pane_alive takes exit 3, and only 3, for "this pane is gone", which gives a claim back.
        for args in (("-s", ses, "-b", other["block_ids"][0]),
                     ("-s", ses[:-12] + "0" * 12, "-b", other["block_ids"][0])):
            rc = s.rex("block", "call", *args, "process").returncode
            expect(rc == 3, "`block call` on a gone pane or session: exit %d, not 3" % rc)
        time.sleep(1)
    finally:
        feed.terminate()
        feed.wait()
    names = set()
    for line in open(events):
        p = json.loads(line)
        e = (p.get("payload") or {}).get("event") or p
        names.add((e.get("payload") or {}).get("name") if e.get("type") == "block_event" else e.get("type"))
    want = {"program_status_changed", "child_exited", "block_closed"}
    expect(want <= names, "`rex events` lacks %s" % ", ".join(sorted(want - names)))


def check_children(s, note):
    """What an init.lua command started, once the command times out or its action ends."""
    seen = {}
    cases = [("times out", "compat_exec", {"hold": 30, "timeout": 2}),
             ("exits", "compat_exec", {"hold": 0, "timeout": 10}),
             ("runs on when its action ends", "compat_start", {"hold": 30, "detach": "no"}),
             ("runs on, detached, when its action ends", "compat_start", {"hold": 30, "detach": "yes"})]
    started = []
    for i, (label, action, args) in enumerate(cases):
        for mode in ("group", "session"):
            pidfile = os.path.join(s.root, "child-%d-%s" % (i, mode))
            s.do(action, mode=mode, pid=pidfile, **args)
            pid, parent = map(int, open(pidfile).read().split())
            s.pids += [pid, parent]
            started.append((label, mode, pid))
    time.sleep(SETTLE)
    for label, mode, pid in started:
        seen.setdefault(label, {})[mode] = "runs on" if alive(pid) else "stopped"
    for label, got in seen.items():
        note("a command that %s: its child in its own process group %s, in a new session %s"
             % (label, got["group"], got["session"]))
        expect(got["session"] == "runs on", "a child in its own session was stopped (%s): rex-agent's "
               "lease keeper and other helpers start that way" % label)
    expect(seen[cases[3][0]]["group"] == "runs on", "`detach = true` didn't outlive its action")


def check_status_timeout(s, note):
    """`rex-agent status` from the palette restarts a lease keeper, then runs past its 8 s."""
    s.spawn("a-live")
    live = s.meta("a-live")
    # Each of these costs status its 2 s grace for a pane that is gone, after a-live's turn.
    for i in range(6):
        name = "z-gone-%d" % i
        s.write_run(name, "meta.json", dict(live, name=name, block=live["block"][:-12] + "%012d" % i))
        s.write_run(name, "status.json", {"state": "working", "turn": 0, "updated": time.time()})
    s.stop_keeper("a-live")
    expect(not s.keeper("a-live"), "a lease keeper runs already, so this shows nothing")
    got = s.do("compat_status")
    expect(got["timed_out"], "status finished in time, so this shows nothing: %s" % got)
    time.sleep(SETTLE)
    pid = s.keeper("a-live")
    expect(pid, "the lease keeper that the timed-out status started was stopped with it")
    note("timed out at %d s; the keeper it started runs on" % STATUS_TIMEOUT)
    for i in range(6):
        shutil.rmtree(os.path.join(s.runs, "z-gone-%d" % i))
    s.stop_keeper("a-live")
    got = s.do("compat_status")
    expect(got["ok"], "status failed: %s" % got)
    time.sleep(1)
    expect(s.keeper("a-live"), "the lease keeper was stopped when its action ended")
    expect(not s.claim("a-live").get("ended"), "the claim was given back")


def check_rex_server(s, note):
    """REX_SERVER values Rex can't read, and what rex-agent makes of a `rex` that then fails."""
    s.spawn("srv")
    sock = os.path.join(s.env["XDG_RUNTIME_DIR"], "rex", "server.sock")
    for label, value in (("empty", ""), ("the socket's URL", "unix://" + sock),
                         ("unreadable", "http//bad url"), ("an unknown scheme", "nope://x")):
        p = s.rex("session", "ls", "--json", env={"REX_SERVER": value})
        note("REX_SERVER %s: exit %d%s" % (label, p.returncode,
                                           ", " + p.stderr.strip().split(". ")[0] if p.returncode else ""))
        if value in ("", "unix://" + sock):
            expect(p.returncode == 0, "a good REX_SERVER fails")
        # Exit 3 would read as "the pane is gone", and the worker's claim would be given back.
        rc = s.rex("block", "call", "-s", s.meta("srv")["session"], "-b", s.meta("srv")["block"],
                   "process", env={"REX_SERVER": value}).returncode
        expect(rc != 3, "a live pane reads as gone under REX_SERVER %s" % label)
        w = s.status(env={"REX_SERVER": value})["srv"]
        expect(w["state"] == "working", "rex-agent status calls the worker %s under REX_SERVER %s"
               % (w["state"], label))
    c = s.claim("srv")
    expect(not c.get("ended") and not c.get("dead_seen"), "the worker looked dead: %s" % c)


def check_skill_agy(s, note):
    """`rex skill setup` for Antigravity beside an agy worker's own hooks."""
    user = os.path.join(s.home, ".gemini", "config", "hooks.json")
    mine = {"mine": {"Stop": [{"type": "command", "command": "true"}]}}
    with open(user, "w") as f:
        json.dump(mine, f)
    name = s.agy
    s.rex_agent("spawn", "--agent", "agy", "--name", name, "--session", s.session(), "--cwd",
                os.path.join(s.home, "work"), "--no-push", "a throwaway worker")
    try:
        own = os.path.join(s.meta(name)["agy_hooks_dir"], ".agents", "hooks.json")
        before = open(own).read()
        p = s.rex("skill", "setup", "--agent", "agy", "--json")
        if p.returncode != 0 and "unknown agent" in p.stderr:
            note("this build's `rex skill setup` doesn't know agy")
            return
        expect(p.returncode == 0, "rex skill setup: " + p.stderr.strip())
        got = json.load(open(user))
        expect(got.get("mine") == mine["mine"], "setup changed the user's own hook")
        added = {k: v for k, v in got.items() if k != "mine"}
        ours = json.loads(before)
        note("it adds %s to ~/.gemini/config/hooks.json; the worker's own file has %s"
             % (json.dumps({k: sorted(v) for k, v in added.items()}),
                json.dumps({k: sorted(v) for k, v in ours.items()})))
        expect(not set(added) & set(ours), "both files use the hook name %s" % (set(added) & set(ours)))
        expect(open(own).read() == before, "setup changed the worker's hooks file")
        cmd = added["rex"]["SessionStart"][0]["command"]
        out = os.path.join(s.root, "hook-out")
        script = s.write("hook.sh", "echo '{}' | %s > %s.new; mv %s.new %s\n" % (cmd, out, out, out))
        s.json("run", "-s", s.session(), "--focus=false", "--json", "--", "sh", script)
        expect(wait_for(lambda: os.path.exists(out), 10), "Rex's hook didn't finish in a pane")
        steps = json.load(open(out))["injectSteps"]
        text = steps[0]["systemMessage"]["systemMessage"]
        naming = "session rename" in text
        note("its hook injects a system message of %d characters; it %s the agent to rename the session"
             % (len(text), "tells" if naming else "doesn't tell"))
        expect(not naming, "Rex's hook tells workers to rename the session, which is the orchestrator's")
        after = open(user).read()
    finally:
        s.rex_agent("close", name)
    expect(open(user).read() == after, "closing the worker changed the user's hooks file")
    expect(not os.path.exists(os.path.dirname(os.path.dirname(own))), "close left the worker's hooks folder")
    p = s.rex("skill", "remove", "--agent", "agy")
    expect(p.returncode == 0 and json.load(open(user)) == mine, "`rex skill remove` doesn't restore the file")


def resume_record(s, name):
    """What Rex makes of the worker's Program Resume record: "trusted", or why it isn't."""
    m = s.meta(name)
    recs = s.json("block", "call", "-s", m["session"], "-b", m["block"], "program_resume_records")["records"]
    if not recs:
        return "no record"
    return "trusted" if recs[0].get("trusted") else recs[0].get("untrusted_reason") or "untrusted"


def back(s, name, before, starts, timeout):
    return wait_for(lambda: s.meta(name).get("revived", 0) > before.get("revived", 0)
                    and len(s.log("start", name)) > starts, timeout)


def recovered(s, name, before, starts, note, label):
    """The worker is back in a new pane: resumed by `rex-agent resume`, with its conversation, its
    claim and a lease keeper."""
    expect(back(s, name, before, starts, 10), "%s: the worker didn't come back" % label)
    start, meta = s.log("start", name)[-1], s.meta(name)
    expect(start["resumed"] and start["sid"] == before["claude_session_id"],
           "%s: it came back without its conversation: %s" % (label, start))
    expect(start["task"] == "compat-1", "%s: it lost its claim's environment" % label)
    expect(not start["token"], "%s: it was given Rex's resume token" % label)
    expect(start["cwd"] == before["cwd"], "%s: it came back in %s" % (label, start["cwd"]))
    expect(meta["block"] == start["block"], "%s: meta.json names another pane than its own" % label)
    expect(len(s.log("start", name)) == starts + 1, "%s: it was started twice" % label)
    expect(wait_for(lambda: s.keeper(name), 5), "%s: it has no lease keeper" % label)
    expect(wait_for(lambda: s.status()[name]["state"] == "working", 5),
           "%s: rex-agent status says %s" % (label, s.status()[name]["state"]))
    claim = s.claim(name)
    expect(not claim.get("ended") and not claim.get("dead_seen"), "%s: its claim: %s" % (label, claim))
    note("%s: it is back, with its conversation, claim and lease keeper" % label)


def tabs_named(s, name):
    windows = s.json("window", "ls", "-s", s.meta(name)["session"], "--json")["windows"]
    return [w["window_id"] for w in windows if w["label"] == name]


def restart(s, name, note, label, go, trusted=True):
    """Restart the server as GO does. The worker must come back: by itself when TRUSTED, or else
    by `rex-agent revive`, with rex-agent not taking the shell in its pane for the worker
    meanwhile. Returns what went wrong, as a list, so that the next restart is still tried."""
    time.sleep(1.5)  # Rex saves what changed a moment ago
    record = resume_record(s, name)
    before, starts = s.meta(name), len(s.log("start", name))
    go()
    if back(s, name, before, starts, 6):
        expect(trusted, "%s: Rex resumed a worker that no rule trusts" % label)
        recovered(s, name, before, starts, note, label + ": resumed by Rex")
        return ["%s: %d tabs have its name" % (label, len(tabs_named(s, name)))] \
            if len(tabs_named(s, name)) != 1 else []
    wrong = ["%s: Rex didn't resume the worker (its record: %s)" % (label, record)] if trusted else []
    state = s.status()[name]["state"]
    if state != "exited":
        wrong.append("%s: only a shell runs in the worker's pane, and rex-agent status says %s, so its "
                     "keeper goes on renewing its claim" % (label, state))
    s.write_config(trust=True)
    s.rex("config", "reload")
    s.rex_agent("revive", name)
    recovered(s, name, before, starts, note, label + ": a plain shell, then `rex-agent revive`")
    for extra in [w for w in tabs_named(s, name) if w != s.meta(name)["window"]]:
        wrong.append("%s: rex-agent revive left the old tab open" % label)
        s.rex("window", "close", "-s", before["session"], extra)
    return wrong


def check_resume_record(s, note):
    """Rex trusts the resume record of every worker: what it isn't told, it can't restore."""
    names = ["rec-%d" % i for i in range(8)]
    for n in names:
        s.rex_agent("spawn", "--name", n, "--session", s.session(), "--cwd",
                    os.path.join(s.home, "work"), "--no-push", "a throwaway worker")
    expect(wait_for(lambda: all(s.log("start", n) for n in names), 15), "a worker didn't start")
    got = [resume_record(s, n) for n in names]
    note("of %d workers: %s" % (len(got), ", ".join("%d %s" % (got.count(x), x) for x in sorted(set(got)))))
    expect(set(got) == {"trusted"}, "Rex wouldn't resume every worker after a restart")


def check_restart(s, note):
    """A real restart of the server under a worker, four ways."""
    name = "w-restart"
    s.spawn(name)
    s.rex_agent("status")  # starts its lease keeper

    def again(how):
        def go():
            s.stop(how)
            s.start()
        return go

    def by_status():
        s.stop()
        # rex-agent's `rex` calls start a missing server: the first one after a stop does.
        s.rex_agent("status", "--json")
        up = s.rex("whoami", "--json").returncode == 0
        note("`rex-agent status` with the server down starts %s" % ("one" if up else "none"))
        s.confined() if up else s.start()

    def untrusted():
        s.write_config(trust=False)
        again("stop")()

    wrong = restart(s, name, note, "rex server stop", again("stop")) \
        + restart(s, name, note, "SIGKILL", again("kill")) \
        + restart(s, name, note, "stopped, and started by rex-agent status", by_status) \
        + restart(s, name, note, "no trust rule", untrusted, trusted=False)
    s.rex_agent("close", name)
    expect(not tabs_named(s, name), "rex-agent close left its tab")
    expect(not wrong, "\n".join(wrong))


def check_upgrade(s, note, new):
    """The package's upgrade: the new CLI against the old server, which runs until its sessions
    end; then the old server's saved sessions under the new one; then the way back."""
    old = s.binary
    name = "w-upgrade"
    s.spawn(name)
    s.rex_agent("status")
    s.use(new)
    check_cli(s, lambda text: None)
    s.spawn("w-mixed")
    expect(s.status()["w-mixed"]["state"] == "working", "the new CLI on the old server: a worker isn't working")
    note("the new CLI on the old server: every command rex-agent runs works, and so does a spawn")
    s.rex_agent("close", "w-mixed")

    def to(binary):
        def go():
            s.stop()
            s.use(binary)
            s.start()
        return go

    wrong = restart(s, name, note, "upgrade", to(new)) + restart(s, name, note, "rollback", to(old))
    expect(not wrong, "\n".join(wrong))


CHECKS = {"config": check_config, "cli": check_cli, "children": check_children,
          "status-timeout": check_status_timeout, "rex-server": check_rex_server,
          "skill-agy": check_skill_agy, "resume-record": check_resume_record,
          "restart": check_restart}


def run_check(name, rex, new=None, rex_agent=REX_AGENT, keep=False):
    """One check on its own scratch server: {name, result, notes, detail}."""
    out = {"check": name, "result": "pass", "notes": [], "detail": ""}
    s = Scratch(rex, rex_agent)
    try:
        s.start()
        s.confined_pane(s.session())
        if name == "upgrade":
            check_upgrade(s, out["notes"].append, new)
        else:
            CHECKS[name](s, out["notes"].append)
    except Failed as e:
        out.update(result="fail", detail=str(e))
    except (subprocess.TimeoutExpired, OSError, ValueError, KeyError, IndexError) as e:
        out.update(result="fail", detail="%s: %s" % (type(e).__name__, e))
    finally:
        left = s.close(keep=keep)
        if keep:
            out["notes"].append("kept %s" % s.root)
        if left:
            out.update(result="fail", detail=(out["detail"] + " left running: pids %s" % left).strip())
    return out


def rex_version(rex):
    p = subprocess.run([rex, "version", "--json"], capture_output=True, text=True, check=True,
                       env={"HOME": tempfile.gettempdir(), "PATH": "/usr/bin:/bin"})
    v = json.loads(p.stdout)
    return "%s (API revision %s)" % (v["rex_version"], v["api_revision"])


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    f = sub.add_parser("fetch")
    f.add_argument("what", help="preview, snapshot, stable or an exact package version")
    f.add_argument("dir")
    r = sub.add_parser("run")
    r.add_argument("--rex", required=True, help="the rex binary to check")
    r.add_argument("--from", dest="old", help="an older rex binary, for the upgrade check")
    r.add_argument("--rex-agent", default=REX_AGENT, help="the rex-agent to check (this checkout's)")
    r.add_argument("--jobs", type=int, default=4, help="checks run at once, each on its own server (4)")
    r.add_argument("--only", action="append", choices=[*CHECKS, "upgrade"], help="repeatable")
    r.add_argument("--json", dest="json_file", help="also write the results to this file")
    r.add_argument("--keep", action="store_true", help="keep each check's scratch folder")
    a = ap.parse_args(argv)
    if a.cmd == "fetch":
        print(fetch(a.what, a.dir))
        return 0
    if a.only and "upgrade" in a.only and not a.old:
        ap.error("the upgrade check needs --from")
    names = a.only or [*CHECKS, *(["upgrade"] if a.old else [])]
    versions = {"rex": rex_version(a.rex), "from": rex_version(a.old) if a.old else None}
    print("rex %s%s" % (versions["rex"], ", from %s" % versions["from"] if a.old else ""), flush=True)
    results = []
    # Ended by a signal, the run still stops its servers and removes its folders.
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, lambda n, frame: sys.exit(128 + n))
    with concurrent.futures.ThreadPoolExecutor(a.jobs) as pool:
        runs = [pool.submit(run_check, name, a.old if name == "upgrade" else a.rex, a.rex, a.rex_agent,
                            a.keep) for name in names]
        try:
            for run in runs:
                got = run.result()
                results.append(got)
                print("%-5s %s" % (got["result"].upper(), got["check"]))
                for n in got["notes"]:
                    print("        " + n.replace("\n", "\n        "))
                if got["detail"]:
                    print("      ! " + got["detail"].replace("\n", "\n        "))
                sys.stdout.flush()
        except Unsafe as e:
            pool.shutdown(cancel_futures=True)
            print("rex_compat: stopped, not confined to the scratch folder: %s" % e, file=sys.stderr)
            return 2
        except BaseException:  # leaving the `with` waits for the running checks' own cleanup
            STOPPING.set()
            pool.shutdown(wait=False, cancel_futures=True)
            raise
    if a.json_file:
        with open(a.json_file, "w") as out:
            json.dump(dict(versions, results=results), out, indent=2)
    return 1 if any(x["result"] == "fail" for x in results) else 0


if __name__ == "__main__":
    sys.exit(main())
