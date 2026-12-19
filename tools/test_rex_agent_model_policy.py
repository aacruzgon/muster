"""Tests of rex-agent's model rules for Codex and agy workers, and of `close` stopping a Codex
worker's turn (#596): `codex_models` / `codex_efforts` / `agy_models` (refusals, defaults) and
`pools` (live workers per pool and account, across every host, refusing when another host can't
be asked), and `close` interrupting the turn in progress on a stand-in Codex daemon (a unix
socket in a temporary folder, never ~/.codex). No SSH, no Rex, no Codex: the script is loaded as
a module with HOME and REX_AGENT_HOME in a temporary folder, and the other host is a stand-in
for `remote()` or a real `rex-agent live` run on another run folder."""

import argparse
import base64
import contextlib
import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "rex-agent", "rex-agent")
ENV_KEYS = ("REX_AGENT_CONFIG", "REX_AGENT_HOME", "REX_AGENT_WORKTREE_ROOT", "REX_AGENT_SHARE",
            "REX_AGENT_ACCOUNTS", "HOME")
POOLS = {"claude+gpt": ["claude-", "gpt-"]}


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.saved = {k: os.environ.get(k) for k in ENV_KEYS}
        for k in ENV_KEYS:
            os.environ.pop(k, None)
        os.environ["HOME"] = self.tmp.name
        os.environ["REX_AGENT_HOME"] = os.path.join(self.tmp.name, "ra")
        # Two extra agy accounts (the default one needs no entry), each with its own profile.
        accounts = [{"label": l, "provider": "agy",
                     "home": os.path.join(self.tmp.name, l, ".gemini", "antigravity-cli")}
                    for l in ("work", "spare")]
        os.environ["REX_AGENT_ACCOUNTS"] = os.path.join(self.tmp.name, "accounts.json")
        with open(os.environ["REX_AGENT_ACCOUNTS"], "w") as f:
            json.dump(accounts, f)
        os.makedirs(os.path.join(self.tmp.name, ".config", "rex-agent"))
        loader = importlib.machinery.SourceFileLoader("rex_agent_policy_under_test", SCRIPT)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        self.ra = importlib.util.module_from_spec(spec)
        loader.exec_module(self.ra)

    def tearDown(self):
        for k, v in self.saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        self.tmp.cleanup()

    def configure(*args, **cfg):
        """Write the config file (JSON, so any python3 reads it) and forget the one in force."""
        self = args[0]
        with open(os.path.join(self.tmp.name, ".config", "rex-agent", "config.json"), "w") as f:
            json.dump(cfg, f)
        self.ra._CONFIG.clear()

    def refused(self, fn, *args):
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            fn(*args)
        return self.ra._last_die[0]

    def add_run(self, root, name, agent="agy", state="working", model="", account="default",
                block=None, **extra):
        """A run folder under ROOT (a REX_AGENT_HOME) with its meta.json and status.json."""
        d = os.path.join(root, "runs", name)
        os.makedirs(d)
        meta = dict({"name": name, "agent": agent, "model": model, "account": account,
                     "session": "session:s", "created": 1.0}, **extra)
        if block:
            meta["block"] = block
        with open(os.path.join(d, "meta.json"), "w") as f:
            json.dump(meta, f)
        with open(os.path.join(d, "status.json"), "w") as f:
            json.dump({"state": state, "turn": 0}, f)
        return d


class SpawnBase(Base):
    """`rex-agent spawn ...` through the real argument parser, stopped where _spawn would open a
    pane: what it would have started with (agent, model, effort, account label)."""

    def spawn(self, *argv):
        ra, seen = self.ra, {}

        def stop(a, session, name, d, task, cwd, agent, label, acct, acct_env, model, effort,
                 claim, started):
            seen.update(agent=agent, model=model, effort=effort, label=label)

        with mock.patch.object(sys, "argv", ["rex-agent", "spawn", "-s", "session:s", "-n", "w1"]
                               + list(argv) + ["brief"]), \
                mock.patch.object(ra, "_spawn", stop), \
                mock.patch.object(ra, "ensure_codex_daemon", lambda *a, **k: None), \
                mock.patch.object(ra, "quota_guard", lambda *a, **k: None), \
                mock.patch.object(ra, "agy_bin", lambda: "/bin/agy"), \
                mock.patch.object(ra.shutil, "which", lambda n, *x: "/bin/" + n):
            ra.main()
        return seen

    def refused_spawn(self, *argv):
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.spawn(*argv)
        return self.ra._last_die[0]


class ConfigTest(Base):
    def test_no_policy_by_default(self):
        c = self.ra.config()
        self.assertEqual((c["codex_models"], c["codex_efforts"], c["agy_models"], c["pools"]),
                         ([], [], [], {}))

    def test_bad_settings_are_refused(self):
        for bad, word in (({"codex_models": "gpt"}, "codex_models"),
                          ({"codex_models": [""]}, "codex_models"),
                          ({"codex_efforts": ["ultra"]}, "codex_efforts"),
                          ({"codex_efforts": "high"}, "codex_efforts"),
                          ({"agy_models": "x"}, "agy_models"),
                          ({"pools": ["codex"]}, "pools"),
                          ({"pools": {"p": {"agent": "claude"}}}, "pools.p"),
                          ({"pools": {"p": {"agent": "agy", "match": "claude-"}}}, "pools.p"),
                          ({"pools": {"p": {"agent": "agy", "max": 0}}}, "pools.p"),
                          ({"pools": {"p": {"agent": "agy", "max": True}}}, "pools.p")):
            self.configure(**bad)
            self.assertIn(word, self.refused(self.ra.config), bad)


class CodexPolicyTest(SpawnBase):
    def setUp(self):
        super().setUp()
        self.configure(codex_models=["gpt-6.2-astra", "gpt-6.2-sol"], codex_efforts=["high"])

    def test_the_first_of_each_list_is_the_default(self):
        got = self.spawn("--agent", "codex")
        self.assertEqual((got["model"], got["effort"]), ("gpt-6.2-astra", "high"))

    def test_a_listed_model_and_effort_are_kept(self):
        got = self.spawn("--agent", "codex", "--model", "gpt-6.2-sol", "--effort", "high")
        self.assertEqual((got["model"], got["effort"]), ("gpt-6.2-sol", "high"))

    def test_a_model_outside_the_list_is_refused_naming_the_allowed_ones(self):
        msg = self.refused_spawn("--agent", "codex", "--model", "gpt-6.2-terra")
        self.assertIn("gpt-6.2-terra", msg)
        self.assertIn("gpt-6.2-astra, gpt-6.2-sol", msg)

    def test_an_effort_outside_the_list_is_refused_naming_the_allowed_ones(self):
        msg = self.refused_spawn("--agent", "codex", "--effort", "xhigh")
        self.assertIn("xhigh", msg)
        self.assertIn("allows high", msg)

    def test_codex_arg_cannot_go_around_the_lists(self):
        for arg in (["-m", "gpt-x"], ["--model=gpt-x"], ["-c", 'model="gpt-x"'],
                    ["--profile=fast"], ["-p", "fast"]):
            msg = self.refused_spawn("--agent", "codex", *["--codex-arg=" + x for x in arg])
            self.assertIn("--model", msg, arg)
        msg = self.refused_spawn("--agent", "codex", "--codex-arg=-c",
                                 "--codex-arg=model_reasoning_effort=xhigh")
        self.assertIn("--effort", msg)
        # Other -c settings and flags pass.
        got = self.spawn("--agent", "codex", "--codex-arg=-c",
                         "--codex-arg=sandbox_workspace_write.network_access=true")
        self.assertEqual(got["model"], "gpt-6.2-astra")

    def test_only_one_list_set(self):
        self.configure(codex_efforts=["medium", "high"])
        got = self.spawn("--agent", "codex")
        self.assertEqual((got["model"], got["effort"]), (None, "medium"))
        self.assertEqual(self.spawn("--agent", "codex", "--model", "anything")["model"], "anything")
        self.assertIn("medium, high", self.refused_spawn("--agent", "codex", "--effort", "low"))

    def test_no_policy_is_todays_behaviour(self):
        self.configure()
        got = self.spawn("--agent", "codex")
        self.assertEqual((got["model"], got["effort"]), (None, None))
        got = self.spawn("--agent", "codex", "--model", "m", "--effort", "xhigh",
                         "--codex-arg=-p", "--codex-arg=x")
        self.assertEqual((got["model"], got["effort"]), ("m", "xhigh"))

    def test_the_lists_leave_claude_and_agy_alone(self):
        got = self.spawn("--agent", "claude", "--model", "opus", "--effort", "xhigh")
        self.assertEqual((got["model"], got["effort"]), ("opus", "xhigh"))
        self.assertEqual(self.spawn("--agent", "agy", "--model", "claude-opus-5-5")["model"],
                         "claude-opus-5-5")


class PoolBase(SpawnBase):
    """Spawns checked against pools, with a stand-in for the other host."""

    POOLS = {"codex": {"agent": "codex", "max": 1},
             "agy-gemini": {"agent": "agy", "match": ["gemini-"], "max": 1},
             "agy-claude-gpt": {"agent": "agy", "match": ["claude-", "gpt-"], "max": 1}}

    def setUp(self):
        super().setUp()
        self.mine = os.environ["REX_AGENT_HOME"]
        self.other = os.path.join(self.tmp.name, "other-host")
        self.remote_calls = []
        self.remote_answer = lambda host, args: subprocess.CompletedProcess(args, 0, "[]", "")

        def remote(host, args, **kw):
            self.remote_calls.append((host, args))
            return self.remote_answer(host, args)

        for p in (mock.patch.object(self.ra, "remote", remote),
                  mock.patch.object(self.ra, "pane_alive", lambda meta: True)):
            p.start()
            self.addCleanup(p.stop)
        self.set_config()

    def set_config(self, **extra):
        cfg = dict(agy_models=["gemini-4-neon-high", "claude-opus-5-5-high"], pools=self.POOLS,
                   hosts={"pc": {"ssh": "me@pc"}})
        cfg.update(extra)
        cfg["self"] = "mac"
        self.configure(**cfg)

    def codex(self, *argv):
        return self.spawn("--agent", "codex", *argv)

    def agy(self, *argv):
        return self.spawn("--agent", "agy", *argv)

    def refused_agy(self, *argv):
        return self.refused_spawn("--agent", "agy", *argv)


class AgyModelTest(PoolBase):
    def test_the_first_allowed_model_is_the_default(self):
        self.assertEqual(self.agy()["model"], "gemini-4-neon-high")
        self.assertEqual(self.agy("--model", "claude-opus-5-5-high")["model"], "claude-opus-5-5-high")

    def test_a_model_outside_the_list_is_refused_naming_the_allowed_ones(self):
        msg = self.refused_agy("--model", "claude-opus-5-5")
        self.assertIn("claude-opus-5-5", msg)
        self.assertIn("gemini-4-neon-high, claude-opus-5-5-high", msg)

    def test_agy_arg_cannot_go_around_the_list(self):
        self.assertIn("--model", self.refused_agy("--agy-arg=--model=claude-x"))
        self.assertIn("--model", self.refused_agy("--agy-arg=--model", "--agy-arg=claude-x"))

    def test_no_list_is_todays_behaviour(self):
        self.set_config(agy_models=[])
        self.assertIsNone(self.agy()["model"])  # agy's own
        self.assertEqual(self.agy("--model", "claude-x")["model"], "claude-x")
        # A model in --agy-arg still counts for the pools.
        self.add_run(self.mine, "g1", model="claude-opus-5-5-high", block="block:g1")
        self.assertIn("g1", self.refused_agy("--agy-arg=--model=gpt-x"))


class PoolTest(PoolBase):
    def test_a_free_pool_starts_and_the_other_host_is_asked(self):
        self.assertEqual(self.agy("--model", "claude-opus-5-5-high")["label"], "default")
        self.assertEqual(self.remote_calls,
                         [("pc", ["live", "--agent", "agy", "--account", "default"])])

    def test_a_live_worker_in_the_pool_refuses_a_spawn_into_it_naming_it(self):
        self.add_run(self.mine, "g1", model="claude-opus-5-5-high", block="block:g1")
        msg = self.refused_agy("--model", "claude-opus-5-5-high")
        self.assertIn("agy-claude-gpt pool allows 1 live worker", msg)
        self.assertIn("g1 on mac (claude-opus-5-5-high)", msg)
        self.assertEqual(self.remote_calls, [])  # this machine settled it: no SSH

    def test_pools_run_side_by_side(self):
        self.add_run(self.mine, "claude1", model="claude-opus-5-5-high", block="block:1")
        self.add_run(self.mine, "cx", agent="codex", model="gpt-6.2-sol", block="block:2")
        self.assertEqual(self.agy("--model", "gemini-4-neon-high")["model"], "gemini-4-neon-high")
        self.set_config(agy_models=[], pools={"gem": self.POOLS["agy-gemini"]})
        self.assertEqual(self.codex()["agent"], "codex")  # no codex pool now

    def test_the_codex_pool_counts_every_codex_worker_whatever_its_model(self):
        self.add_run(self.mine, "cx", agent="codex", model="", block="block:c")
        msg = self.refused_spawn("--agent", "codex", "--model", "gpt-6.2-sol")
        self.assertIn("codex pool", msg)
        self.assertIn("cx on mac", msg)
        # An agy worker is another pool; so is a Codex worker on another account.
        self.assertEqual(self.agy()["agent"], "agy")

    def test_max_above_one_allows_that_many(self):
        self.set_config(pools={"agy": {"agent": "agy", "max": 2}})
        self.add_run(self.mine, "a1", model="gemini-4-neon-high", block="block:1")
        self.assertEqual(self.agy()["agent"], "agy")
        self.add_run(self.mine, "a2", model="claude-opus-5-5-high", block="block:2")
        msg = self.refused_agy()
        self.assertIn("allows 2 live workers", msg)
        self.assertIn("a1 on mac", msg)
        self.assertIn("a2 on mac", msg)

    def test_models_prefixes_match_case_insensitively(self):
        self.set_config(agy_models=[], pools={"cg": {"agent": "agy", "match": ["Claude-", "GPT-"]}})
        self.add_run(self.mine, "g1", model="gpt-6.2-sol", block="block:g1")
        self.assertIn("g1", self.refused_agy("--model", "CLAUDE-opus"))
        self.assertEqual(self.agy("--model", "gemini-x")["model"], "gemini-x")

    def test_other_accounts_ended_workers_and_other_agents_dont_count(self):
        self.add_run(self.mine, "other-acct", model="claude-opus-5-5-high", account="work", block="block:2")
        self.add_run(self.mine, "closed", model="claude-opus-5-5-high", state="closed", block="block:3")
        self.add_run(self.mine, "exited", model="claude-opus-5-5-high", state="exited", block="block:4")
        self.add_run(self.mine, "a-codex", agent="codex", model="gpt-6.2-sol", account="work", block="block:5")
        self.add_run(self.mine, "a-claude", agent="claude", model="claude-opus-5-5-high", block="block:6")
        self.assertEqual(self.agy("--model", "claude-opus-5-5-high")["label"], "default")

    def test_a_done_worker_whose_pane_is_open_is_live_but_one_whose_pane_is_gone_is_not(self):
        self.add_run(self.mine, "idle", model="claude-opus-5-5-high", state="done", block="block:i")
        self.assertIn("idle", self.refused_agy("--model", "claude-opus-5-5-high"))
        with mock.patch.object(self.ra, "pane_alive", lambda meta: False), \
                mock.patch.object(self.ra, "PANE_GRACE", 0):
            self.assertEqual(self.agy("--model", "claude-opus-5-5-high")["agent"], "agy")

    def test_the_account_is_the_one_asked_for(self):
        self.add_run(self.mine, "w", model="claude-opus-5-5-high", account="work", block="block:w")
        msg = self.refused_agy("--account", "work", "--model", "claude-opus-5-5-high")
        self.assertIn("account work", msg)
        self.assertEqual(self.agy("--account", "spare", "--model", "claude-opus-5-5-high")["label"],
                         "spare")

    def test_a_live_worker_on_another_host_refuses_it_naming_worker_and_host(self):
        ws = [{"name": "pcw", "agent": "agy", "model": "gpt-6.2-sol", "account": "default"}]
        self.remote_answer = lambda h, args: subprocess.CompletedProcess(args, 0, json.dumps(ws), "")
        msg = self.refused_agy("--model", "claude-opus-5-5-high")
        self.assertIn("pcw on pc (gpt-6.2-sol)", msg)
        # A worker there in another pool doesn't block this one.
        ws[0]["model"] = "gemini-4-neon-high"
        self.assertEqual(self.agy("--model", "claude-opus-5-5-high")["agent"], "agy")

    def test_a_worker_here_and_one_there_both_count_toward_max(self):
        self.set_config(pools={"agy": {"agent": "agy", "max": 2}})
        self.add_run(self.mine, "here", model="gemini-4-neon-high", block="block:h")
        ws = [{"name": "there", "agent": "agy", "model": "gemini-4-neon-high", "account": "default"}]
        self.remote_answer = lambda h, args: subprocess.CompletedProcess(args, 0, json.dumps(ws), "")
        msg = self.refused_agy()
        self.assertIn("here on mac", msg)
        self.assertIn("there on pc", msg)

    def test_an_unreachable_or_unreadable_other_host_refuses_the_spawn(self):
        for answer in (subprocess.CompletedProcess([], 255, "", "ssh: connect to host pc: refused"),
                       subprocess.CompletedProcess([], 2, "", "rex-agent: invalid choice: 'live'"),
                       subprocess.CompletedProcess([], 0, "not json", ""),
                       subprocess.CompletedProcess([], 0, '{"name": "x"}', "")):
            self.remote_answer = lambda h, args, answer=answer: answer
            for fn in (self.refused_agy, lambda *a: self.refused_spawn("--agent", "codex", *a)):
                msg = fn()
                self.assertIn("can't ask pc", msg)
                self.assertIn("refusing", msg)
        # A model in no pool has nothing to ask.
        self.set_config(agy_models=[], pools={"cg": {"agent": "agy", "match": ["claude-"]}})
        self.assertEqual(self.agy("--model", "gemini-x")["model"], "gemini-x")

    def test_no_pools_is_todays_behaviour(self):
        self.set_config(pools={})
        self.add_run(self.mine, "g1", model="claude-opus-5-5-high", block="block:g1")
        self.assertEqual(self.agy("--model", "claude-opus-5-5-high")["agent"], "agy")
        self.assertEqual(self.remote_calls, [])

    def test_live_lists_a_machines_open_workers_as_json(self):
        """What the other host answers, from its real subcommand on its own run folder."""
        self.add_run(self.other, "pcw", model="gpt-6.2-sol")
        self.add_run(self.other, "pcw-other", model="gpt-6.2-sol", account="work")
        self.add_run(self.other, "pcw-closed", model="gpt-6.2-sol", state="closed")
        self.add_run(self.other, "pcw-claude", agent="claude", model="opus")
        self.add_run(self.other, "pcx", agent="codex", model="gpt-6.2-astra")

        def over_there(host, args, **kw):
            return subprocess.run([sys.executable, SCRIPT] + args, capture_output=True, text=True,
                                  env=dict(os.environ, REX_AGENT_HOME=self.other))

        with mock.patch.object(self.ra, "remote", over_there):
            msg = self.refused_agy("--model", "claude-opus-5-5-high")
            self.assertIn("pcw on pc", msg)
            self.assertNotIn("pcw-other", msg)
            self.assertIn("pcx on pc", self.refused_spawn("--agent", "codex"))
            self.assertEqual(self.agy("--account", "spare", "--model", "claude-opus-5-5-high")["label"],
                             "spare")


class FakeCodexDaemon:
    """A stand-in for the Codex app-server daemon: JSON-RPC over a WebSocket on a unix socket,
    enough for `close`: initialize, thread/read, thread/turns/list and turn/interrupt."""

    def __init__(self, path, turn_status="inProgress", thread_status="active", stops=True):
        self.path = path
        self.turn = {"id": "turn-1", "status": turn_status, "items": []}
        self.thread_status = thread_status
        self.stops = stops  # whether turn/interrupt ends the turn
        self.calls = []
        self.srv = socket.socket(socket.AF_UNIX)
        self.srv.bind(path)
        self.srv.listen(5)
        self.alive = True
        threading.Thread(target=self.accept, daemon=True).start()

    def stop(self):
        self.alive = False
        self.srv.close()

    def accept(self):
        while self.alive:
            try:
                conn, _ = self.srv.accept()
            except OSError:
                return
            threading.Thread(target=self.serve, args=(conn,), daemon=True).start()

    def serve(self, conn):
        buf = b""
        try:
            while b"\r\n\r\n" not in buf:
                buf += conn.recv(4096)
            head, buf = buf.split(b"\r\n\r\n", 1)
            key = next(l.split(b":", 1)[1].strip() for l in head.split(b"\r\n")
                       if l.lower().startswith(b"sec-websocket-key"))
            acc = base64.b64encode(hashlib.sha1(
                key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
            conn.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                         b"Connection: Upgrade\r\nSec-WebSocket-Accept: " + acc + b"\r\n\r\n")

            def take(k):
                nonlocal buf
                while len(buf) < k:
                    d = conn.recv(65536)
                    if not d:
                        raise EOFError
                    buf += d
                out, buf = buf[:k], buf[k:]
                return out

            while True:
                b0, b1 = take(2)
                n = b1 & 0x7f
                if n == 126:
                    n = struct.unpack(">H", take(2))[0]
                elif n == 127:
                    n = struct.unpack(">Q", take(8))[0]
                mask = take(4)
                data = bytes(b ^ mask[i % 4] for i, b in enumerate(take(n)))
                if b0 & 0x0f == 8:
                    return
                msg = json.loads(data)
                if "id" not in msg:
                    continue
                self.reply(conn, msg)
        except (OSError, EOFError):
            pass
        finally:
            conn.close()

    def reply(self, conn, msg):
        method, p = msg["method"], msg.get("params") or {}
        self.calls.append((method, p))
        if method == "thread/read":
            res = {"thread": {"id": p["threadId"], "status": {"type": self.thread_status}}}
        elif method == "thread/turns/list":
            res = {"data": [self.turn]}
        elif method == "turn/interrupt":
            if self.stops:
                self.turn["status"] = "interrupted"
            res = {}
        else:
            res = {}
        data = json.dumps({"id": msg["id"], "result": res}).encode()
        hdr = bytes([0x81, len(data)]) if len(data) < 126 else \
            bytes([0x81, 126]) + struct.pack(">H", len(data))
        conn.sendall(hdr + data)

    def interrupts(self):
        return [p for m, p in self.calls if m == "turn/interrupt"]


class CloseTest(Base):
    def setUp(self):
        super().setUp()
        # A short path: unix socket paths top out near 100 bytes.
        self.sockdir = tempfile.mkdtemp(prefix="cx")
        self.addCleanup(lambda: __import__("shutil").rmtree(self.sockdir, ignore_errors=True))
        self.sock = os.path.join(self.sockdir, "s")
        self.events = []
        ra = self.ra
        for p in (mock.patch.object(ra, "close_worker_pane",
                                    lambda meta, name: self.events.append("pane closed") or ""),
                  mock.patch.object(ra, "stop_codex_watcher",
                                    lambda meta, name: self.events.append("watcher stopped")),
                  mock.patch.object(ra, "ensure_codex_watcher",
                                    lambda d, name, meta: self.events.append("watcher restarted")),
                  mock.patch.object(ra, "keeper_pid", lambda d, name: None),
                  mock.patch.object(ra, "live_claim", lambda d: None),
                  mock.patch.object(ra, "CODEX_INTERRUPT_WAIT", 1)):
            p.start()
            self.addCleanup(p.stop)

    def worker(self, name="cx", **meta):
        meta = dict({"agent": "codex", "codex_sock": self.sock, "codex_thread": "th-1",
                     "block": "block:b", "window": "w", "placement": "tab"}, **meta)
        return self.add_run(os.environ["REX_AGENT_HOME"], name, **meta)

    def close(self, name="cx", force=False):
        a = argparse.Namespace(name=name, done=False, blocked=None, remove_worktree=False,
                               force=force)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.ra.cmd_close(a)
        return out.getvalue()

    def status(self, d):
        with open(os.path.join(d, "status.json")) as f:
            return json.load(f)["state"]

    def test_a_running_turn_is_interrupted_and_confirmed_before_the_pane_closes(self):
        daemon = FakeCodexDaemon(self.sock)
        self.addCleanup(daemon.stop)
        d = self.worker()
        out = self.close()
        self.assertEqual(daemon.interrupts(), [{"threadId": "th-1", "turnId": "turn-1"}])
        self.assertEqual(daemon.turn["status"], "interrupted")
        self.assertIn("interrupted its Codex turn turn-1", out)
        self.assertIn("confirmed: it is now interrupted", out)
        self.assertEqual(self.events, ["watcher stopped", "pane closed"])
        self.assertEqual(self.status(d), "closed")

    def test_the_thread_is_read_from_codex_json_when_meta_has_none(self):
        daemon = FakeCodexDaemon(self.sock)
        self.addCleanup(daemon.stop)
        d = self.worker(codex_thread=None)
        with open(os.path.join(d, "codex.json"), "w") as f:
            json.dump({"thread": "th-9"}, f)
        self.close()
        self.assertEqual(daemon.interrupts(), [{"threadId": "th-9", "turnId": "turn-1"}])

    def test_an_idle_worker_gets_no_interrupt(self):
        for thread_status, turn_status in (("idle", "completed"), ("active", "completed")):
            daemon = FakeCodexDaemon(self.sock + "i", turn_status=turn_status,
                                     thread_status=thread_status)
            self.addCleanup(daemon.stop)
            self.worker("cx-%s-%s" % (thread_status, turn_status), codex_sock=self.sock + "i")
            out = self.close("cx-%s-%s" % (thread_status, turn_status))
            self.assertEqual(daemon.interrupts(), [])
            self.assertIn("no turn", out)
            self.assertIn("closed cx-", out)
            daemon.stop()
            os.unlink(self.sock + "i")

    def test_a_daemon_that_doesnt_answer_means_no_turn_to_stop(self):
        d = self.worker()
        out = self.close()
        self.assertIn("didn't answer", out)
        self.assertEqual(self.status(d), "closed")

    def test_a_turn_that_wont_stop_refuses_the_close_and_leaves_the_worker_as_it_was(self):
        daemon = FakeCodexDaemon(self.sock, stops=False)
        self.addCleanup(daemon.stop)
        d = self.worker()
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.close()
        msg = self.ra._last_die[0]
        self.assertIn("still inProgress", msg)
        self.assertIn("--force", msg)
        self.assertEqual(self.events, ["watcher stopped", "watcher restarted"])  # pane left open
        self.assertEqual(self.status(d), "working")
        # --force closes the pane anyway, and says what happened to the turn.
        self.events.clear()
        out = self.close(force=True)
        self.assertIn("still inProgress", out)
        self.assertEqual(self.events, ["watcher stopped", "pane closed"])
        self.assertEqual(self.status(d), "closed")

    def test_a_claude_worker_is_closed_as_before(self):
        d = self.add_run(os.environ["REX_AGENT_HOME"], "cl", agent="claude", block="block:b")
        out = self.close("cl")
        self.assertEqual(out.strip(), "closed cl")
        self.assertEqual(self.events, ["pane closed"])
        self.assertEqual(self.status(d), "closed")


if __name__ == "__main__":
    unittest.main()
