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
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "rex-agent", "rex-agent")
MODULE = os.path.join(HERE, "rex-agent", "rex_agent.py")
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
        loader = importlib.machinery.SourceFileLoader("rex_agent_policy_under_test", MODULE)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        self.ra = importlib.util.module_from_spec(spec)
        loader.exec_module(self.ra)
        # Never the real daemon: a socket that nothing listens on, unless a test starts one.
        self.ra.CODEX_SOCK = os.path.join(self.tmp.name, "no-daemon.sock")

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
            json.dump({"state": state, "turn": 0, "updated": time.time()}, f)
        return d


class SpawnBase(Base):
    """`rex-agent spawn ...` through the real argument parser, stopped where _spawn would open a
    pane: what it would have started with (agent, model, effort, account label)."""

    during = None  # called inside the spawn, where it would open its pane

    def spawn(self, *argv, name="w1"):
        ra, seen = self.ra, {}

        def stop(a, session, name, d, task, cwd, agent, label, acct, acct_env, model, effort,
                 claim, started):
            seen.update(agent=agent, model=model, effort=effort, label=label)
            if self.during:
                self.during()

        with mock.patch.object(sys, "argv", ["rex-agent", "spawn", "-s", "session:s", "-n", name]
                               + list(argv) + ["brief"]), \
                mock.patch.object(ra, "_spawn", stop), \
                mock.patch.object(ra, "ensure_codex_daemon", lambda *a, **k: None), \
                mock.patch.object(ra, "quota_guard", lambda *a, **k: None), \
                mock.patch.object(ra, "agy_bin", lambda: "/bin/agy"), \
                mock.patch.object(ra.shutil, "which", lambda n, *x: "/bin/" + n):
            ra.main()
        return seen

    def refused_spawn(self, *argv, **kw):
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.spawn(*argv, **kw)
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

    def test_a_role_is_ignored_with_a_note_and_never_picks_a_claude_model(self):
        with contextlib.redirect_stderr(io.StringIO()) as err:
            got = self.spawn("--agent", "codex", "--role", "deep")
        self.assertEqual((got["model"], got["effort"]), ("gpt-6.2-astra", "high"))
        self.assertIn("--role deep ignored", err.getvalue())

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

    def test_the_allow_list_refuses_every_spelling_of_a_model_effort_or_profile(self):
        # The audit's bypasses (clap takes a value glued to a short flag; the later -c wins) and
        # the keys that set an effort or model without being named so.
        for arg in (["-cmodel_reasoning_effort=xhigh"], ["-c", "plan_mode_reasoning_effort=xhigh"],
                    ["-pdeep"], ["-m", "x"], ["-mgpt-x"], ["--model", "x"], ["--model=x"],
                    ["--config=model=\"x\""], ["-c", "model_provider=x"], ["-cmodel=x"],
                    ["-c", "profiles.p.model=x"], ["--oss"], ["--enable=fast"], ["-c"],
                    ["-i", "pic.png"], ["hello"], ["-C", "/elsewhere"], ["-s"],
                    # Another account's daemon would put the worker in the wrong pool.
                    ["--remote", "unix:///other/sock"], ["--remote=unix://"]):
            self.assertIsNotNone(self.ra.codex_arg_refusal(arg), arg)
            self.refused_spawn("--agent", "codex", *["--codex-arg=" + x for x in arg])

    def test_the_allow_list_passes_sandbox_and_approval_settings(self):
        for arg in (["-s", "workspace-write"], ["-sread-only"], ["--sandbox=read-only"],
                    ["-a", "never"], ["-anever"], ["--ask-for-approval", "on-request"],
                    ["--add-dir", "/x"], ["--add-dir=/x"],
                    ["-c", "sandbox_workspace_write.network_access=true"],
                    ["-csandbox_workspace_write.network_access=false"],
                    ["--config=approval_policy=\"never\""], ["-c", "permissions.x.network.enabled=true"],
                    ["--approve-for-me"], ["--dangerously-bypass-approvals-and-sandbox"],
                    ["--no-daemon"], ["--search"], []):
            self.assertIsNone(self.ra.codex_arg_refusal(arg), arg)
        got = self.spawn("--agent", "codex", "--codex-arg=-s", "--codex-arg=read-only",
                         "--codex-arg=-csandbox_workspace_write.network_access=false")
        self.assertEqual(got["model"], "gpt-6.2-astra")

    def test_only_one_list_set(self):
        self.configure(codex_efforts=["medium", "high"])
        got = self.spawn("--agent", "codex")
        self.assertEqual((got["model"], got["effort"]), (None, "medium"))
        self.assertEqual(self.spawn("--agent", "codex", "--model", "anything")["model"], "anything")
        self.assertIn("medium, high", self.refused_spawn("--agent", "codex", "--effort", "low"))
        # The allow-list holds with either list set.
        self.refused_spawn("--agent", "codex", "--codex-arg=-cmodel_reasoning_effort=xhigh")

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
                  mock.patch.object(self.ra, "rex_answers", lambda: True),
                  mock.patch.object(self.ra, "PANE_GRACE", 0),
                  mock.patch.object(self.ra, "REVIVE_SETTLE", 0),
                  mock.patch.object(self.ra, "CLOSE_SETTLE", 0),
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

    def codex(self, *argv, **kw):
        return self.spawn("--agent", "codex", *argv, **kw)

    def agy(self, *argv, **kw):
        return self.spawn("--agent", "agy", *argv, **kw)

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

    def test_agy_reads_go_style_flags_so_every_spelling_of_model_is_refused(self):
        # agy parses with Go's flag package: -model is --model, and the --agy-arg comes last.
        for arg in (["-model", "claude-opus-5-5-high"], ["-model=claude-opus-5-5-high"],
                    ["--model=claude-opus-5-5-high"], ["--agent=x"], ["-settings", "{}"],
                    ["--settings={}"], ["--effort", "max"], ["-p"], ["hello"], ["---model=x"],
                    ["--mode"]):
            self.assertIsNotNone(self.ra.agy_arg_refusal(arg), arg)
            self.refused_agy(*["--agy-arg=" + x for x in arg])

    def test_the_allow_list_passes_mode_folders_and_boolean_flags(self):
        for arg in (["--mode", "plan"], ["-mode", "plan"], ["--mode=plan"], ["-mode=accept-edits"],
                    ["--add-dir", "/x"], ["--sandbox"], ["-sandbox=true"],
                    ["--dangerously-skip-permissions"], ["--disable-slash-commands"], []):
            self.assertIsNone(self.ra.agy_arg_refusal(arg), arg)
        self.assertEqual(self.agy("--agy-arg=-mode", "--agy-arg=plan")["model"], "gemini-4-neon-high")

    def test_agy_arg_model_reads_every_spelling_and_the_last_wins(self):
        f = self.ra.agy_arg_model
        self.assertIsNone(f([]))
        self.assertEqual(f(["--model", "a"]), "a")
        self.assertEqual(f(["-model", "a"]), "a")
        self.assertEqual(f(["-model=a"]), "a")
        self.assertEqual(f(["--model=a", "-model", "b"]), "b")
        self.assertIsNone(f(["--mode", "model"]))

    def test_a_model_given_through_agy_arg_without_a_list_is_not_passed_twice(self):
        self.set_config(agy_models=[], pools={})
        seen = {}
        with mock.patch.object(self.ra, "write_agy_hooks", lambda *x, **k: self.tmp.name), \
                mock.patch.object(self.ra, "own_claude_session", lambda: None), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                mock.patch.object(self.ra, "share_root", lambda: self.tmp.name), \
                mock.patch.object(self.ra, "agy_bin", lambda: "/bin/agy"), \
                mock.patch.object(self.ra, "rex", lambda *a, **k: (_ for _ in ()).throw(RuntimeError)):
            a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False,
                                   permission_mode=None, agy_arg=["-model", "claude-x"], split=False)
            d = self.ra.run_dir("dup")
            cwd = os.path.join(self.tmp.name, "plain")
            os.makedirs(cwd)
            with self.assertRaises(RuntimeError):
                self.ra._spawn(a, "session:s", "dup", d, "brief", cwd, "agy", None, None, [],
                               "claude-x", None, None, [])
        with open(os.path.join(d, "first-launch.json")) as f:
            cmd = json.load(f)["cmd"]
        self.assertNotIn("--model", cmd)
        self.assertEqual(cmd.count("claude-x"), 1)

    def test_a_spawn_with_no_model_is_refused_while_an_agy_pool_names_models(self):
        self.set_config(agy_models=[])
        msg = self.refused_agy()
        self.assertIn("agy_models", msg)
        # A pool with no `match` takes any model, known or not; and no agy pool, no question.
        self.set_config(agy_models=[], pools={"agy": {"agent": "agy"}})
        self.assertIsNone(self.agy()["model"])
        self.set_config(agy_models=[], pools={"codex": {"agent": "codex"}})
        self.assertIsNone(self.agy()["model"])

    def test_no_list_is_todays_behaviour(self):
        self.set_config(agy_models=[], pools={})
        self.assertIsNone(self.agy()["model"])  # agy's own
        self.assertEqual(self.agy("--model", "claude-x")["model"], "claude-x")
        self.set_config(agy_models=[])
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
        with mock.patch.object(self.ra, "pane_alive", lambda meta: False):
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


class ReservationBase(PoolBase):
    """A spawn that has passed the check holds its place until its run exists (the audit's race)."""

    def reservations(self):
        """The names of the spawns that hold a reservation (one file per spawn process)."""
        d = self.ra.pools_dir()
        files = sorted(os.listdir(d)) if os.path.isdir(d) else []
        return sorted(json.load(open(os.path.join(d, f)))["name"] for f in files)



class ReservationTest(ReservationBase):
    def test_a_second_spawn_while_the_first_is_starting_is_refused(self):
        inner = {}

        def second():
            self.during = None
            inner["reserved"] = self.reservations()
            inner["msg"] = self.refused_spawn("--agent", "codex", name="w2")

        self.during = second
        self.codex()
        self.assertEqual(inner["reserved"], ["w1"])
        self.assertIn("w1 on mac", inner["msg"])
        # The first spawn is over (its stand-in never wrote a run): the place is free again.
        self.assertEqual(self.reservations(), [])
        self.assertEqual(self.codex(name="w3")["agent"], "codex")

    def test_the_reservation_is_released_when_the_spawn_fails(self):
        def fail():
            raise RuntimeError("worktree add failed")

        self.during = fail
        with self.assertRaises(RuntimeError):
            self.codex()
        self.assertEqual(self.reservations(), [])

    def test_the_reservation_is_written_before_the_other_host_is_asked(self):
        seen = []
        self.remote_answer = lambda h, args: seen.append(self.reservations()) or \
            subprocess.CompletedProcess(args, 0, "[]", "")
        self.codex()
        self.assertEqual(seen, [["w1"]])

    def test_an_exception_while_the_other_host_is_asked_releases_the_reservation(self):
        def boom(h, args):
            raise KeyboardInterrupt

        self.remote_answer = boom
        with self.assertRaises(KeyboardInterrupt), contextlib.redirect_stderr(io.StringIO()):
            self.codex()
        self.assertEqual(self.reservations(), [])

    def test_a_refusal_by_the_other_host_releases_the_reservation(self):
        self.remote_answer = lambda h, args: subprocess.CompletedProcess(args, 255, "", "no route")
        self.refused_spawn("--agent", "codex")
        self.assertEqual(self.reservations(), [])

    def test_a_spawn_on_each_machine_at_once_makes_both_refuse(self):
        """This machine's spawn sees the other's reservation, which `live` reports there."""
        ws = [{"name": "pcw", "agent": "codex", "model": "", "account": "default"}]
        self.remote_answer = lambda h, args: subprocess.CompletedProcess(args, 0, json.dumps(ws), "")
        self.assertIn("pcw on pc", self.refused_spawn("--agent", "codex"))
        self.assertEqual(self.reservations(), [])

    def test_a_reservation_whose_process_is_gone_is_dropped(self):
        os.makedirs(self.ra.pools_dir())
        path = os.path.join(self.ra.pools_dir(), "old.json")
        with open(path, "w") as f:
            json.dump({"name": "old", "agent": "codex", "model": "", "account": "default",
                       "pid": 2 ** 22 + 12345}, f)
        self.assertEqual(self.codex()["agent"], "codex")
        self.assertFalse(os.path.exists(path))

    def test_a_reservation_stops_counting_once_its_run_has_a_meta_json(self):
        """The run's own record counts then, not both."""
        self.set_config(pools={"codex": {"agent": "codex", "max": 2}})
        os.makedirs(self.ra.pools_dir())
        with open(os.path.join(self.ra.pools_dir(), "r1.json"), "w") as f:
            json.dump({"name": "r1", "agent": "codex", "model": "", "account": "default",
                       "pid": os.getpid(), "created": time.time()}, f)
        self.add_run(self.mine, "r1", agent="codex", block="block:r")
        self.assertEqual(len(self.ra.live_workers("codex", "default")), 1)
        self.assertEqual(self.codex()["agent"], "codex")  # one of two places is used

    def test_the_check_and_the_reservation_are_one_step_under_the_lock(self):
        events, real = [], self.ra.pools_lock

        @contextlib.contextmanager
        def lock():
            events.append("locked")
            with real():
                yield
            events.append("unlocked")

        self.remote_answer = lambda h, args: events.append("asked") or \
            subprocess.CompletedProcess(args, 0, "[]", "")
        with mock.patch.object(self.ra, "pools_lock", lock):
            self.codex()
        self.assertEqual(events, ["locked", "unlocked", "asked"])  # reserved inside the lock
        # A real second process blocks on the lock while this one holds it.
        with real():
            p = subprocess.Popen([sys.executable, "-c", (
                "import importlib.machinery as m, importlib.util as u;"
                "l=m.SourceFileLoader('r',%r);sp=u.spec_from_loader('r',l);r=u.module_from_spec(sp);"
                "l.exec_module(r)\nwith r.pools_lock(): print('got it')") % MODULE],
                stdout=subprocess.PIPE, text=True, env=dict(os.environ))
            time.sleep(0.5)
            self.assertIsNone(p.poll())  # still waiting
        self.assertIn("got it", p.communicate(timeout=10)[0])


class RexDownTest(PoolBase):
    def test_workers_are_not_counted_gone_when_rex_cant_be_asked(self):
        self.add_run(self.mine, "cx", agent="codex", block="block:c")
        with mock.patch.object(self.ra, "pane_alive", lambda meta: False), \
                mock.patch.object(self.ra, "rex_answers", lambda: False):
            self.assertIn("Rex doesn't answer", self.refused(self.ra.live_workers, "codex", "default"))
            self.assertIn("Rex doesn't answer", self.refused_spawn("--agent", "codex"))
            # `live` for another host's spawn exits non-zero with nothing on stdout.
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.refused(self.ra.cmd_live, argparse.Namespace(agent="codex", account="default"))
            self.assertEqual(out.getvalue(), "")

    def test_the_grace_for_a_gone_pane_is_spent_once_not_per_worker(self):
        for i in range(8):
            self.add_run(self.mine, "old%d" % i, agent="codex", state="working", block="block:%d" % i)
        slept = []
        with mock.patch.object(self.ra, "pane_alive", lambda meta: False), \
                mock.patch.object(self.ra.time, "sleep", lambda t: slept.append(t)):
            self.ra.live_workers("codex", "default")
        self.assertEqual(slept, [self.ra.PANE_GRACE])


class ReviveBase(PoolBase):
    def old_worker(self, name="old", state="closed", model="gpt-6.2-astra"):
        d = self.add_run(self.mine, name, agent="codex", state=state, block="block:" + name,
                         model=model, codex_thread="th-" + name, cwd=self.tmp.name,
                         launch=["env", "/bin/codex", "-C", self.tmp.name, "-m", model])
        with open(os.path.join(d, "codex.json"), "w") as f:
            json.dump({"thread": "th-" + name}, f)

    def revive(self, *names):
        out = io.StringIO()
        with mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                mock.patch.object(self.ra, "pane_alive",
                                  lambda meta: not meta.get("block", "").startswith("block:old")), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=list(names), dry_run=True, session=None))
        return out.getvalue()



class ReviveTest(ReviveBase):
    def test_reviving_while_another_worker_holds_the_pool_is_refused(self):
        self.add_run(self.mine, "live1", agent="codex", block="block:1", model="gpt-6.2-astra")
        self.old_worker()
        out = self.revive("old")
        self.assertIn("can't revive", out)
        self.assertIn("live1 on mac", out)
        self.assertNotIn("would run", out)

    def test_reviving_into_a_free_pool_goes_ahead(self):
        self.old_worker()
        self.assertIn("would run", self.revive("old"))

    def test_reviving_when_another_host_holds_the_pool_is_refused(self):
        self.old_worker()
        ws = [{"name": "pcw", "agent": "codex", "model": "", "account": "default"}]
        self.remote_answer = lambda h, args: subprocess.CompletedProcess(args, 0, json.dumps(ws), "")
        self.assertIn("pcw on pc", self.revive("old"))
        self.remote_answer = lambda h, args: subprocess.CompletedProcess(args, 255, "", "no route")
        self.assertIn("can't ask pc", self.revive("old"))

    def test_two_workers_of_one_pool_are_not_both_revived_by_one_call(self):
        self.old_worker("old1")
        self.old_worker("old2")
        calls = []
        real = self.ra.rex
        out = io.StringIO()

        def rex(*a, **k):
            calls.append(a)
            return subprocess.CompletedProcess(a, 0, json.dumps({"window_id": "w", "block_ids": ["b"]}), "")

        with mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                mock.patch.object(self.ra, "rex", rex), \
                mock.patch.object(self.ra, "pane_alive",
                                  lambda meta: not meta.get("block", "").startswith("block:old")), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["old1", "old2"], dry_run=False, session=None))
        self.assertIn("old1: revived", out.getvalue())
        self.assertIn("old2: can't revive", out.getvalue())
        self.assertIn("old1 on mac", out.getvalue())


class FakeCodexDaemon:
    """A stand-in for the Codex app-server daemon: JSON-RPC over a WebSocket on a unix socket,
    enough for `close`: initialize, thread/read, thread/turns/list and turn/interrupt."""

    def __init__(self, path, turn_status="inProgress", thread_status="active", stops=True,
                 hang_on=(), respawn=False, delay=0, drop_on=(), stubborn=False):
        self.path = path
        self.turn = {"id": "turn-1", "status": turn_status, "items": []}
        self.turns = [self.turn]  # newest first
        self.hang_on = hang_on    # methods that are never answered
        self.delay = delay        # seconds before each answer
        self.drop_on = drop_on    # methods that make it hang up
        self.stubborn = stubborn  # a turn started after the first interrupt ignores interrupts
        self.respawn = respawn    # the first interrupt is followed by a new turn (a late `tell`)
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
        if method in self.hang_on:
            return
        if method in self.drop_on:
            conn.close()
            return
        time.sleep(self.delay)
        if method == "thread/read":
            res = {"thread": {"id": p["threadId"], "status": {"type": self.thread_status}}}
        elif method == "thread/turns/list":
            res = {"data": self.turns[:p.get("limit") or 1]}
        elif method == "turn/interrupt":
            if self.stops:
                for t in self.turns:
                    if t["id"] == p["turnId"] and not (self.stubborn and t["id"] == "turn-2"):
                        t["status"] = "interrupted"
                if self.respawn and len(self.turns) == 1:
                    self.turns.insert(0, {"id": "turn-2", "status": "inProgress", "items": []})
            res = {}
        else:
            res = {}
        data = json.dumps({"id": msg["id"], "result": res}).encode()
        hdr = bytes([0x81, len(data)]) if len(data) < 126 else \
            bytes([0x81, 126]) + struct.pack(">H", len(data))
        conn.sendall(hdr + data)

    def interrupts(self):
        return [p for m, p in self.calls if m == "turn/interrupt"]


class CloseBase(Base):
    def setUp(self):
        super().setUp()
        # A short path: unix socket paths top out near 100 bytes.
        self.sockdir = tempfile.mkdtemp(prefix="cx")
        self.addCleanup(lambda: shutil.rmtree(self.sockdir, ignore_errors=True))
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
                  mock.patch.object(ra, "CODEX_INTERRUPT_WAIT", 1),
                  mock.patch.object(ra, "CLOSE_SETTLE", 0)):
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



class CloseTest(CloseBase):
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
        self.assertIn("isn't running", out)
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


class CodexTurnBase(PoolBase):
    """A Codex worker whose pane was closed by hand still holds the pool while its turn runs."""

    def setUp(self):
        super().setUp()
        self.sockdir = tempfile.mkdtemp(prefix="cx")
        self.addCleanup(lambda: shutil.rmtree(self.sockdir, ignore_errors=True))
        self.sock = os.path.join(self.sockdir, "s")
        self.set_config(pools={"codex": {"agent": "codex"}}, hosts={})
        p = mock.patch.object(self.ra, "pane_alive", lambda meta: False)
        p.start()
        self.addCleanup(p.stop)

    def gone_worker(self, state="exited"):
        self.add_run(self.mine, "cx", agent="codex", state=state, block="block:gone",
                     codex_sock=self.sock, codex_thread="th-1")



class CodexTurnPoolTest(CodexTurnBase):
    def test_a_running_turn_counts_though_the_pane_is_gone(self):
        daemon = FakeCodexDaemon(self.sock)
        self.addCleanup(daemon.stop)
        for state in ("exited", "closed"):
            self.gone_worker(state)
            self.assertIn("cx on mac", self.refused_spawn("--agent", "codex"))
            self.assertEqual(daemon.interrupts(), [])  # counting only: revive must still work
            self.tmp_run_remove("cx")

    def tmp_run_remove(self, name):
        shutil.rmtree(os.path.join(self.mine, "runs", name))

    def test_an_idle_or_completed_one_doesnt(self):
        for thread_status, turn_status in (("idle", "completed"), ("active", "completed")):
            sock = self.sock + thread_status
            daemon = FakeCodexDaemon(sock, turn_status=turn_status, thread_status=thread_status)
            self.addCleanup(daemon.stop)
            self.add_run(self.mine, "cx-" + thread_status, agent="codex", state="exited",
                         block="block:gone", codex_sock=sock, codex_thread="th-1")
            self.assertEqual(self.codex(name="n-" + thread_status)["agent"], "codex")

    def test_no_daemon_means_nothing_runs_but_a_hung_one_is_not_guessed_free(self):
        self.gone_worker()
        with mock.patch.object(self.ra, "CODEX_SOCK", self.sock):
            self.assertEqual(self.codex()["agent"], "codex")  # nothing listens
        def hung(**kw):
            raise socket.timeout("timed out")

        with mock.patch.object(self.ra, "Codex", hung):
            self.assertIn("cx on mac", self.refused_spawn("--agent", "codex", name="w9"))

    def test_runs_older_than_a_week_are_not_asked(self):
        d = self.add_run(self.mine, "stale", agent="codex", state="exited", block="block:gone",
                         codex_sock=self.sock, codex_thread="th-1")
        with open(os.path.join(d, "status.json"), "w") as f:
            json.dump({"state": "exited", "updated": time.time() - 8 * 86400}, f)
        daemon = FakeCodexDaemon(self.sock)
        self.addCleanup(daemon.stop)
        self.assertEqual(self.codex()["agent"], "codex")
        self.assertEqual(daemon.calls, [])


class CloseGuardTest(CloseBase):
    def test_a_daemon_that_accepts_but_never_answers_refuses_the_close(self):
        srv = socket.socket(socket.AF_UNIX)
        srv.bind(self.sock)
        srv.listen(5)
        threading.Thread(target=lambda: srv.accept(), daemon=True).start()
        self.addCleanup(srv.close)
        d = self.worker()
        with mock.patch.object(self.ra, "CODEX_STOP_TIMEOUT", 0.5), \
                self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.close()
        self.assertIn("--force", self.ra._last_die[0])
        self.assertEqual(self.events, ["watcher stopped", "watcher restarted"])  # pane left open
        self.assertEqual(self.status(d), "working")
        with mock.patch.object(self.ra, "CODEX_STOP_TIMEOUT", 0.5):
            out = self.close(force=True)
        self.assertEqual(self.status(d), "closed")
        self.assertIn("didn't answer", out)

    def test_a_tell_while_the_turn_is_being_stopped_is_refused_and_the_mark_goes_after(self):
        daemon = FakeCodexDaemon(self.sock)
        self.addCleanup(daemon.stop)
        d = self.worker()
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        seen = {}
        real = self.ra.codex_stop_turn

        def stop(meta, d_):
            seen["marked"] = os.path.exists(mark)
            # The pane is open, so the only reason left to refuse is the marker.
            with mock.patch.object(self.ra, "pane_gone", lambda d__, m: (False, m)), \
                    self.assertRaises(self.ra.DeliverError) as e:
                self.ra.deliver("cx", "hello", sender="x", raise_on_error=True)
            seen["why"] = str(e.exception)
            return real(meta, d_)

        with mock.patch.object(self.ra, "codex_stop_turn", stop):
            self.close()
        self.assertIn("being closed", seen["why"])
        self.assertTrue(seen["marked"])
        self.assertFalse(os.path.exists(mark))

    def test_a_refused_close_takes_the_mark_away(self):
        daemon = FakeCodexDaemon(self.sock, stops=False)
        self.addCleanup(daemon.stop)
        d = self.worker()
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.close()
        self.assertFalse(os.path.exists(os.path.join(d, self.ra.CLOSING_MARK)))


class ReservationNamesTest(ReservationBase):
    def test_two_spawns_with_one_name_dont_both_pass_and_dont_free_each_others_place(self):
        """The default name is w%m%d-%H%M%S: two unnamed spawns in one second share it."""
        inner = {}

        def second():
            self.during = None
            inner["msg"] = self.refused_spawn("--agent", "codex", name="w1")
            inner["after"] = self.reservations()

        self.during = second
        self.codex(name="w1")
        self.assertIn("already starting", inner["msg"])
        self.assertEqual(inner["after"], ["w1"])  # the refused one didn't delete the first's place

    def test_a_same_name_spawn_is_refused_even_when_the_pool_has_room(self):
        self.set_config(pools={"codex": {"agent": "codex", "max": 5}})
        inner = {}

        def second():
            self.during = None
            inner["msg"] = self.refused_spawn("--agent", "codex", name="w1")

        self.during = second
        self.codex(name="w1")
        self.assertIn("already starting", inner["msg"])

    def test_an_old_reservation_goes_even_when_its_pid_lives(self):
        os.makedirs(self.ra.pools_dir())
        path = os.path.join(self.ra.pools_dir(), "old.json")
        with open(path, "w") as f:
            json.dump({"name": "old", "agent": "codex", "model": "", "account": "default",
                       "pid": os.getpid(), "created": time.time() - 2 * 3600}, f)
        self.assertEqual(self.codex()["agent"], "codex")
        self.assertFalse(os.path.exists(path))

    def test_the_other_host_is_asked_within_twelve_seconds(self):
        kws = []
        self.remote_answer = lambda h, args: subprocess.CompletedProcess(args, 0, "[]", "")
        real = self.ra.remote

        def remote(host, args, **kw):
            kws.append(kw)
            return real(host, args, **kw)
        with mock.patch.object(self.ra, "remote", remote):
            self.codex()
        self.assertEqual([kw.get("timeout") for kw in kws], [12])


class ReservationMoreTest(ReservationBase):
    def test_a_codex_and_an_agy_spawn_of_one_name_keep_their_own_reservations(self):
        """One file per spawn process, not per name: the agy spawn's cleanup leaves the codex one."""
        inner = {}

        def agy_one():
            self.during = None
            self.agy("--model", "gemini-4-neon-high", name="w1")
            inner["after"] = self.reservations()

        self.during = agy_one
        self.codex(name="w1")
        self.assertEqual(inner["after"], ["w1"])  # the codex spawn's, still held

    def test_a_reservation_whose_process_is_gone_is_dropped_though_it_is_recent(self):
        os.makedirs(self.ra.pools_dir())
        path = os.path.join(self.ra.pools_dir(), "gone.json")
        with open(path, "w") as f:
            json.dump({"name": "gone", "agent": "codex", "model": "", "account": "default",
                       "pid": 2 ** 22 + 777, "created": time.time()}, f)
        self.assertEqual(self.ra.pool_reservations("codex", "default"), [])
        self.assertFalse(os.path.exists(path))

    def test_a_name_whose_pane_has_opened_since_this_spawn_began_is_refused(self):
        """The spawn A has written its meta.json (its reservation stops counting) before B,
        which passed the early name check, takes the lock."""
        got = {}

        def during():
            self.during = None
            self.add_run(self.mine, "w1", agent="codex", model="gpt-6.2-astra", block="block:a")
            try:
                self.ra.reserve_pool("codex", "gpt-6.2-astra", "default", "w1")
                got["b"] = "reserved"
            except SystemExit:
                got["b"] = "refused: " + self.ra._last_die[0]

        self.during = during
        with contextlib.redirect_stderr(io.StringIO()):
            self.codex(name="w1")
        self.assertIn("refused: a worker named w1 exists already", got["b"])
        self.assertEqual(self.reservations(), [])

    def test_the_refusal_names_the_restart_stops_turns_and_other_accounts(self):
        w = [{"name": "x", "agent": "codex", "model": "", "account": "default", "unsure": True}]
        msg = self.ra.pool_full(["codex"], "codex", "default", [("mac", w[0])])
        self.assertIn("codex app-server daemon restart", msg)
        self.assertIn("CODEX_HOME", msg)
        self.assertIn("stops any turn still running", msg)


class AgyEffortTest(PoolBase):
    def test_agy_effort_is_refused_while_agy_models_is_set(self):
        msg = self.refused_agy("--model", "claude-opus-5-5-high", "--effort", "max")
        self.assertIn("carry the effort", msg)
        self.refused_agy("--effort", "low")
        self.assertEqual(self.agy("--model", "claude-opus-5-5-high")["effort"], None)

    def test_without_the_list_agy_effort_passes_as_before(self):
        self.set_config(agy_models=[], pools={})
        self.assertEqual(self.agy("--model", "x", "--effort", "max")["effort"], "max")


class HungDaemonPoolTest(CodexTurnBase):
    """A daemon that connects and then answers nothing, or only some calls."""

    def runs(self, n=4, state="closed"):
        for i in range(n):
            self.add_run(self.mine, "c%d" % i, agent="codex", state=state, block="block:g",
                         codex_sock=self.sock, codex_thread="th-%d" % i)

    def test_a_daemon_that_hangs_after_connecting_costs_one_deadline_not_one_per_thread(self):
        daemon = FakeCodexDaemon(self.sock, hang_on=("thread/read",))
        self.addCleanup(daemon.stop)
        self.runs()
        with mock.patch.object(self.ra, "POOL_ASK_SECONDS", 1):
            t0 = time.time()
            rows = self.ra.live_workers("codex", "default")
            took = time.time() - t0
        self.assertEqual(sorted(r["name"] for r in rows), ["c0", "c1", "c2", "c3"])
        self.assertTrue(all(r.get("unsure") for r in rows))
        self.assertLess(took, 3)  # four runs at a deadline each would take 4 s and more
        self.assertEqual(len([c for c in daemon.calls if c[0] == "thread/read"]), 1)

    def test_when_the_deadline_runs_out_the_threads_not_yet_asked_count_as_running(self):
        daemon = FakeCodexDaemon(self.sock, delay=0.3, thread_status="idle")
        self.addCleanup(daemon.stop)
        self.runs(8)
        with mock.patch.object(self.ra, "POOL_ASK_SECONDS", 1):
            t0 = time.time()
            rows = self.ra.live_workers("codex", "default")
            took = time.time() - t0
        asked = len([c for c in daemon.calls if c[0] == "thread/read"])
        self.assertLess(asked, 8)  # it stopped asking at the deadline
        # The answered ones were idle; the rest are unsure, the one cut off by the deadline too.
        self.assertIn(len(rows), (8 - asked, 8 - asked + 1))
        self.assertTrue(all(r["unsure"] for r in rows))
        self.assertLess(took, 1.6)

    def test_slow_answers_cant_run_over_the_deadline(self):
        daemon = FakeCodexDaemon(self.sock, delay=0.8)  # each answer just inside the deadline
        self.addCleanup(daemon.stop)
        self.runs(3)
        with mock.patch.object(self.ra, "POOL_ASK_SECONDS", 1):
            t0 = time.time()
            rows = self.ra.live_workers("codex", "default")
            took = time.time() - t0
        self.assertLess(took, 1.6)
        self.assertTrue(rows and all(r["unsure"] for r in rows))

    def test_the_deadline_fits_in_what_another_host_waits_for_it(self):
        r = self.ra
        self.assertLess(r.POOL_ASK_SECONDS + r.PANE_GRACE + 2, r.POOL_REMOTE_SECONDS)

    def test_a_connection_that_drops_mid_ask_counts_the_threads_not_answered(self):
        daemon = FakeCodexDaemon(self.sock, drop_on=("thread/read",))
        self.addCleanup(daemon.stop)
        self.runs(3)
        rows = self.ra.live_workers("codex", "default")
        self.assertEqual(sorted(r["name"] for r in rows), ["c0", "c1", "c2"])
        self.assertTrue(all(r["unsure"] for r in rows))

    def test_a_read_timeout_on_one_thread_counts_it_and_the_rest_not_asked(self):
        daemon = FakeCodexDaemon(self.sock, hang_on=("thread/turns/list",))
        self.addCleanup(daemon.stop)
        self.runs(2)
        with mock.patch.object(self.ra, "POOL_ASK_SECONDS", 1):
            rows = self.ra.live_workers("codex", "default")
        self.assertEqual(len(rows), 2)
        self.assertTrue(all(r["unsure"] for r in rows))

    def test_the_refusal_says_the_daemon_doesnt_answer_and_how_to_clear_it(self):
        daemon = FakeCodexDaemon(self.sock, hang_on=("thread/read",))
        self.addCleanup(daemon.stop)
        self.runs(1)
        with mock.patch.object(self.ra, "POOL_ASK_SECONDS", 1):
            msg = self.refused_spawn("--agent", "codex")
        self.assertIn("daemon doesn't answer", msg)
        self.assertIn("codex app-server daemon restart", msg)

    def test_a_healthy_answer_is_not_marked_unsure(self):
        daemon = FakeCodexDaemon(self.sock)
        self.addCleanup(daemon.stop)
        self.runs(1, state="exited")
        rows = self.ra.live_workers("codex", "default")
        self.assertEqual([r.get("unsure") for r in rows], [None])
        self.assertNotIn("doesn't answer", self.refused_spawn("--agent", "codex"))

    def test_a_connect_failure_that_isnt_no_daemon_counts_but_no_daemon_doesnt(self):
        self.runs(1, state="exited")
        self.assertEqual(self.ra.live_workers("codex", "default"), [])  # nothing listens
        long_sock = os.path.join(self.sockdir, "x" * 200)  # AF_UNIX path too long: not ENOENT
        self.add_run(self.mine, "long", agent="codex", state="exited", block="block:g",
                     codex_sock=long_sock, codex_thread="th-9")
        rows = self.ra.live_workers("codex", "default")
        self.assertEqual([r["name"] for r in rows], ["long"])
        self.assertTrue(rows[0]["unsure"])

    def test_a_run_whose_turn_close_confirmed_stopped_is_not_asked(self):
        daemon = FakeCodexDaemon(self.sock)
        self.addCleanup(daemon.stop)
        self.add_run(self.mine, "done", agent="codex", state="closed", block="block:g",
                     codex_sock=self.sock, codex_thread="th-1", turn_stopped=time.time())
        self.assertEqual(self.ra.live_workers("codex", "default"), [])
        self.assertEqual(daemon.calls, [])


class ResumeTest(Base):
    def test_resume_forgets_that_the_turn_was_stopped(self):
        d = self.add_run(os.environ["REX_AGENT_HOME"], "cx", agent="codex", state="closed",
                         block="block:old", turn_stopped=time.time(), cwd=self.tmp.name)
        ra = self.ra
        with mock.patch.object(ra, "revive_command", lambda *a: (["/bin/codex", "resume", "t"], "")), \
                mock.patch.object(ra, "rex", lambda *a, **k: subprocess.CompletedProcess(a, 1, "", "")), \
                mock.patch.object(ra, "start_trust_watch", lambda *a: None), \
                mock.patch.object(ra, "ensure_codex_watcher", lambda *a: None), \
                mock.patch.object(ra, "exec_worker", lambda *a, **k: None):
            ra.cmd_resume(argparse.Namespace(name="cx"))
        with open(os.path.join(d, "meta.json")) as f:
            meta = json.load(f)
        self.assertNotIn("turn_stopped", meta)
        self.assertEqual(meta["revived"], 1)


class NoDaemonTest(Base):
    def test_only_a_missing_socket_or_a_refused_connection_is_no_daemon(self):
        import errno
        for no, expect in ((errno.ENOENT, True), (errno.ECONNREFUSED, True), (errno.EACCES, False),
                           (errno.ETIMEDOUT, False), (None, False)):
            e = self.ra.CodexError("x")
            e.errno = no
            self.assertEqual(e.no_daemon, expect, no)

    def test_connecting_records_the_errno(self):
        with self.assertRaises(self.ra.CodexError) as e:
            self.ra.Codex(sock=os.path.join(self.tmp.name, "missing.sock"))
        self.assertTrue(e.exception.no_daemon)
        with self.assertRaises(self.ra.CodexError) as e:
            self.ra.Codex(sock=os.path.join(self.tmp.name, "x" * 200))
        self.assertFalse(e.exception.no_daemon)


class CloseMoreTest(CloseBase):
    def test_a_connect_failure_that_isnt_no_daemon_refuses_the_close(self):
        d = self.worker(codex_sock=os.path.join(self.sockdir, "x" * 200))
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.close()
        self.assertIn("couldn't reach its Codex daemon", self.ra._last_die[0])
        self.assertEqual(self.status(d), "working")

    def test_a_daemon_that_hangs_on_thread_read_refuses_the_close(self):
        daemon = FakeCodexDaemon(self.sock, hang_on=("thread/read",))
        self.addCleanup(daemon.stop)
        d = self.worker()
        with mock.patch.object(self.ra, "CODEX_STOP_TIMEOUT", 0.5), \
                self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.close()
        self.assertIn("--force", self.ra._last_die[0])
        self.assertEqual(self.status(d), "working")
        self.assertEqual(self.events, ["watcher stopped", "watcher restarted"])

    def test_an_interrupted_close_leaves_neither_the_mark_nor_the_worker_without_a_watcher(self):
        d = self.worker()

        def boom(meta, d_):
            raise KeyboardInterrupt

        with mock.patch.object(self.ra, "codex_stop_turn", boom), self.assertRaises(KeyboardInterrupt):
            self.close()
        self.assertFalse(os.path.exists(os.path.join(d, self.ra.CLOSING_MARK)))
        self.assertEqual(self.events, ["watcher stopped", "watcher restarted"])

    def test_a_marker_whose_process_is_gone_doesnt_block_a_tell(self):
        d = self.worker()
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        with open(mark, "w") as f:
            f.write("%d\n" % (2 ** 22 + 4321))  # a pid nothing runs
        self.assertFalse(self.ra.closing_in_progress(d))
        self.assertFalse(os.path.exists(mark))
        with open(mark, "w") as f:
            f.write("%d\n" % os.getpid())
        self.assertTrue(self.ra.closing_in_progress(d))

    def test_a_second_look_that_cant_stop_a_new_turn_refuses_the_close(self):
        daemon = FakeCodexDaemon(self.sock, respawn=True, stubborn=True)
        self.addCleanup(daemon.stop)
        d = self.worker()
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            self.close()
        self.assertIn("turn-2", self.ra._last_die[0])
        self.assertEqual(self.status(d), "working")
        self.assertEqual(self.events, ["watcher stopped", "watcher restarted"])
        with open(os.path.join(d, "meta.json")) as f:
            self.assertNotIn("turn_stopped", json.load(f))

    def test_a_marker_whose_pid_was_reused_by_another_process_is_ignored(self):
        d = self.worker()
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        with open(mark, "w") as f:  # our own live pid, but a start time that isn't ours
            f.write("%d\nThu Jan  1 00:00:00 1970" % os.getpid())
        self.assertFalse(self.ra.closing_in_progress(d))
        self.assertFalse(os.path.exists(mark))
        with open(mark, "w") as f:  # the real thing, as `close` writes it
            f.write("%d\n%s" % (os.getpid(), self.ra.proc_start(os.getpid())))
        self.assertTrue(self.ra.closing_in_progress(d))

    def test_a_turn_a_late_tell_started_is_stopped_too(self):
        daemon = FakeCodexDaemon(self.sock, respawn=True)
        self.addCleanup(daemon.stop)
        d = self.worker()
        out = self.close()
        self.assertEqual([p["turnId"] for p in daemon.interrupts()], ["turn-1", "turn-2"])
        self.assertIn("turn-2", out)
        self.assertEqual(self.status(d), "closed")

    def test_close_marks_the_run_when_the_turn_is_confirmed_stopped(self):
        daemon = FakeCodexDaemon(self.sock)
        self.addCleanup(daemon.stop)
        d = self.worker()
        self.close()
        with open(os.path.join(d, "meta.json")) as f:
            self.assertTrue(json.load(f).get("turn_stopped"))

    def test_a_forced_close_doesnt(self):
        daemon = FakeCodexDaemon(self.sock, stops=False)
        self.addCleanup(daemon.stop)
        d = self.worker()
        self.close(force=True)
        with open(os.path.join(d, "meta.json")) as f:
            self.assertNotIn("turn_stopped", json.load(f))


class ReviveMoreTest(ReviveBase):
    def test_an_unreachable_host_doesnt_give_a_mid_task_workers_claim_back(self):
        self.old_worker("cx", state="exited")
        released = []
        self.remote_answer = lambda h, args: subprocess.CompletedProcess(args, 255, "", "no route")
        out = io.StringIO()
        with mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                mock.patch.object(self.ra, "pane_alive", lambda meta: False), \
                mock.patch.object(self.ra, "live_claim", lambda d: {"task": "muster-9"}), \
                mock.patch.object(self.ra, "muster_release_dead",
                                  lambda n, d, why: released.append(n) or True), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["cx"], dry_run=False, session=None))
        self.assertEqual(released, [])
        self.assertIn("can't revive now", out.getvalue())
        self.assertIn("can't ask pc", out.getvalue())

    def test_a_full_pool_still_gives_the_claim_back(self):
        self.old_worker("cx", state="exited")
        self.add_run(self.mine, "live1", agent="codex", block="block:1", model="gpt-6.2-astra")
        released = []
        out = io.StringIO()
        with mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                mock.patch.object(self.ra, "pane_alive",
                                  lambda meta: not meta.get("block", "").startswith("block:old")
                                  and meta.get("block") != "block:cx"), \
                mock.patch.object(self.ra, "live_claim", lambda d: {"task": "muster-9"}), \
                mock.patch.object(self.ra, "muster_release_dead",
                                  lambda n, d, why: released.append(n) or True), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["cx"], dry_run=False, session=None))
        self.assertEqual(released, ["cx"])

    def test_a_spawn_while_revive_brings_a_worker_back_is_refused(self):
        self.old_worker("old", state="exited")
        got = {}

        def rex(*a, **k):
            if a[:2] == ("window", "new"):
                got["reserved"] = os.listdir(self.ra.pools_dir())
                try:
                    got["spawn"] = self.codex(name="w2")["agent"]
                except SystemExit:
                    got["spawn"] = "refused: " + self.ra._last_die[0]
                return subprocess.CompletedProcess(a, 0, json.dumps({"window_id": "w"}), "")
            return subprocess.CompletedProcess(a, 0, "", "")

        with mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                mock.patch.object(self.ra, "rex", rex), \
                mock.patch.object(self.ra, "pane_alive",
                                  lambda meta: not meta.get("block", "").startswith("block:old")), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["old"], dry_run=False, session=None))
        self.assertEqual(len(got["reserved"]), 1)
        self.assertIn("old on mac", got["spawn"])
        self.assertEqual(os.listdir(self.ra.pools_dir()), [])  # released afterwards

    def test_the_place_is_held_until_the_new_pane_has_recorded_itself(self):
        self.old_worker("old", state="exited")
        d = os.path.join(self.mine, "runs", "old")
        out = io.StringIO()

        def rex(*a, **k):
            if a[:2] == ("window", "new"):
                def record():  # `resume` in the new tab points meta.json at its pane
                    time.sleep(0.6)
                    meta = json.load(open(os.path.join(d, "meta.json")))
                    meta["block"] = "block:new"
                    json.dump(meta, open(os.path.join(d, "meta.json"), "w"))
                threading.Thread(target=record, daemon=True).start()
                return subprocess.CompletedProcess(a, 0, json.dumps({"window_id": "w"}), "")
            return subprocess.CompletedProcess(a, 0, "", "")

        def run():
            with mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                    mock.patch.object(self.ra, "rex", rex), \
                    mock.patch.object(self.ra, "REVIVE_SETTLE", 5), \
                    mock.patch.object(self.ra, "pane_alive", lambda meta: meta.get("block") == "block:new"), \
                    contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                self.ra.cmd_revive(argparse.Namespace(names=["old"], dry_run=False, session=None))

        th = threading.Thread(target=run)
        th.start()
        time.sleep(0.3)
        self.assertEqual(len(os.listdir(self.ra.pools_dir())), 1)  # still held, the pane unrecorded
        th.join(10)
        self.assertEqual(os.listdir(self.ra.pools_dir()), [])  # released once it recorded itself

    def test_two_workers_come_back_into_room_for_two(self):
        """The first one's new pane is recorded before the second is checked: it counts once."""
        self.set_config(pools={"codex": {"agent": "codex", "max": 2}})
        self.old_worker("old1", state="exited")
        self.old_worker("old2", state="exited")
        released, out = [], io.StringIO()

        def rex(*a, **k):
            if a[:2] == ("window", "new"):
                name = a[4]
                p = os.path.join(self.mine, "runs", name, "meta.json")
                m = json.load(open(p))
                m["block"] = "block:new-" + name  # what `resume` in the new tab does
                json.dump(m, open(p, "w"))
                json.dump({"state": "done", "updated": time.time()},
                          open(os.path.join(os.path.dirname(p), "status.json"), "w"))
                return subprocess.CompletedProcess(a, 0, json.dumps({"window_id": "w"}), "")
            return subprocess.CompletedProcess(a, 0, "", "")

        with mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                mock.patch.object(self.ra, "rex", rex), \
                mock.patch.object(self.ra, "pane_alive",
                                  lambda meta: meta.get("block", "").startswith("block:new")), \
                mock.patch.object(self.ra, "live_claim", lambda d: {"task": "muster-9"}), \
                mock.patch.object(self.ra, "muster_release_dead",
                                  lambda n, d, why: released.append(n) or True), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["old1", "old2"], dry_run=False, session=None))
        self.assertIn("old1: revived", out.getvalue())
        self.assertIn("old2: revived", out.getvalue())
        self.assertEqual(released, [])

    def test_the_second_is_refused_when_room_is_for_one(self):
        out = io.StringIO()  # (the default pool max is 1)
        self.old_worker("old1", state="exited")
        self.old_worker("old2", state="exited")

        def rex(*a, **k):
            if a[:2] == ("window", "new"):
                name = a[4]
                p = os.path.join(self.mine, "runs", name, "meta.json")
                m = json.load(open(p))
                m["block"] = "block:new-" + name
                json.dump(m, open(p, "w"))
                json.dump({"state": "done", "updated": time.time()},
                          open(os.path.join(os.path.dirname(p), "status.json"), "w"))
                return subprocess.CompletedProcess(a, 0, json.dumps({"window_id": "w"}), "")
            return subprocess.CompletedProcess(a, 0, "", "")

        with mock.patch.object(self.ra, "session_layout", lambda s: ([], [])), \
                mock.patch.object(self.ra, "rex", rex), \
                mock.patch.object(self.ra, "pane_alive",
                                  lambda meta: meta.get("block", "").startswith("block:new")), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            self.ra.cmd_revive(argparse.Namespace(names=["old1", "old2"], dry_run=False, session=None))
        self.assertIn("old1: revived", out.getvalue())
        self.assertIn("old2: can't revive", out.getvalue())
        self.assertIn("allows 1 live worker", out.getvalue())

    def test_a_dry_run_leaves_no_reservation(self):
        self.old_worker()
        self.revive("old")
        self.assertEqual(os.listdir(self.ra.pools_dir()) if os.path.isdir(self.ra.pools_dir()) else [], [])


def env_without_locale(**extra):
    e = {k: v for k, v in os.environ.items() if k not in ("LANG", "LC_ALL", "LC_TIME")}
    e.update(extra)
    return e


class ClosingMarkerEnvironmentTest(CloseBase):
    """`close` writes the marker in its environment; `tell` checks it in its own (a Rex pane, an
    SSH session, a launchd or systemd job). The close is alive throughout, so every check
    during the stop must say "closing"."""

    def check_during_close(self, close_env, tell_env):
        d = self.worker()
        seen = {}

        def stop(meta, d_):
            with mock.patch.dict(os.environ, tell_env, clear=True):
                seen["closing"] = self.ra.closing_in_progress(d_)
                seen["mark left"] = os.path.exists(os.path.join(d_, self.ra.CLOSING_MARK))
            return " (stand-in: no turn)", True

        with mock.patch.dict(os.environ, close_env, clear=True), \
                mock.patch.object(self.ra, "codex_stop_turn", stop):
            self.close()
        return seen

    def test_close_in_en_CA_tell_without_LANG(self):
        seen = self.check_during_close(env_without_locale(LANG="en_CA.UTF-8"), env_without_locale())
        self.assertTrue(seen["closing"])
        self.assertTrue(seen["mark left"])

    def test_close_and_tell_in_different_TZ(self):
        seen = self.check_during_close(env_without_locale(TZ="America/Toronto"),
                                       env_without_locale(TZ="UTC"))
        self.assertTrue(seen["closing"])

    def test_tell_with_LC_ALL_or_LC_TIME_set_agrees_with_a_plain_close(self):
        # LANG=C or LC_TIME=C in place of LC_ALL=C would give way to these.
        for tell_env in (env_without_locale(LC_ALL="de_DE.UTF-8"),
                         env_without_locale(LC_TIME="de_DE.UTF-8"),
                         env_without_locale(LC_ALL="ja_JP.UTF-8", LANG="fr_FR.UTF-8")):
            self.tmp_cleanup_worker()
            seen = self.check_during_close(env_without_locale(), tell_env)
            self.assertTrue(seen["closing"], tell_env)
            self.tmp_cleanup_worker()
            seen = self.check_during_close(tell_env, env_without_locale())
            self.assertTrue(seen["closing"], tell_env)

    def tmp_cleanup_worker(self):
        shutil.rmtree(os.path.join(os.environ["REX_AGENT_HOME"], "runs", "cx"), ignore_errors=True)

    def test_same_environment_still_holds(self):
        seen = self.check_during_close(env_without_locale(LANG="en_CA.UTF-8"),
                                       env_without_locale(LANG="en_CA.UTF-8"))
        self.assertTrue(seen["closing"])


class PoolDedupeTest(PoolBase):
    """pool_full counts a (host, name) once: two different workers of one name on two hosts are
    two, and two names on one host are two."""

    def w(self, name, **k):
        return dict({"name": name, "agent": "codex", "model": "", "account": "default"}, **k)

    def test_same_name_on_two_hosts_counts_two(self):
        self.set_config(pools={"codex": {"agent": "codex", "max": 2}})
        msg = self.ra.pool_full(["codex"], "codex", "default",
                                [("mac", self.w("w1")), ("pc", self.w("w1"))])
        self.assertIsNotNone(msg)
        self.assertIn("has 2", msg)

    def test_two_names_on_one_host_count_two(self):
        self.set_config(pools={"codex": {"agent": "codex", "max": 2}})
        self.assertIsNotNone(self.ra.pool_full(["codex"], "codex", "default",
                                               [("mac", self.w("a")), ("mac", self.w("b"))]))

    def test_a_name_twice_on_one_host_counts_once(self):
        self.set_config(pools={"codex": {"agent": "codex", "max": 2}})
        self.assertIsNone(self.ra.pool_full(["codex"], "codex", "default",
                                            [("mac", self.w("a")), ("mac", self.w("a"))]))


class DelayByMethod(FakeCodexDaemon):
    def __init__(self, path, delays=None, **kw):
        self.delays = delays or {}
        super().__init__(path, **kw)

    def reply(self, conn, msg):
        time.sleep(self.delays.get(msg["method"], 0))
        return super().reply(conn, msg)


class DeadlineTest(CodexTurnBase):
    runs = HungDaemonPoolTest.runs

    def test_a_slow_daemon_with_many_threads_stays_inside(self):
        daemon = FakeCodexDaemon(self.sock, delay=0.4, thread_status="active")
        self.addCleanup(daemon.stop)
        self.runs(6)
        with mock.patch.object(self.ra, "POOL_ASK_SECONDS", 1):
            t0 = time.time()
            rows = self.ra.live_workers("codex", "default")
            took = time.time() - t0
        self.assertLess(took, 1.4)
        self.assertEqual(len(rows), 6)  # every turn is inProgress or not answered: all live

    def test_drop_on_turns_list_counts_from_that_thread(self):
        daemon = FakeCodexDaemon(self.sock, drop_on=("thread/turns/list",))
        self.addCleanup(daemon.stop)
        self.runs(3)
        rows = self.ra.live_workers("codex", "default")
        self.assertEqual(sorted(r["name"] for r in rows), ["c0", "c1", "c2"])
        self.assertTrue(all(r["unsure"] for r in rows))


    def test_a_slow_turns_list_stays_inside_too(self):
        """The second call of a thread gets what is left, not what was left at connect."""
        daemon = DelayByMethod(self.sock, delays={"thread/read": 1.0, "thread/turns/list": 1.5})
        self.addCleanup(daemon.stop)
        self.runs(1)
        with mock.patch.object(self.ra, "POOL_ASK_SECONDS", 2):
            t0 = time.time()
            rows = self.ra.live_workers("codex", "default")
            took = time.time() - t0
        self.assertLess(took, 2.25)
        self.assertTrue(rows and all(r.get("unsure") for r in rows))

    def test_a_daemon_that_hangs_on_initialize_costs_the_deadline(self):
        daemon = FakeCodexDaemon(self.sock, hang_on=("initialize",))
        self.addCleanup(daemon.stop)
        self.runs(2)
        with mock.patch.object(self.ra, "POOL_ASK_SECONDS", 1):
            t0 = time.time()
            rows = self.ra.live_workers("codex", "default")
            took = time.time() - t0
        self.assertLess(took, 1.6)
        self.assertEqual(len(rows), 2)
        self.assertTrue(all(r.get("unsure") for r in rows))


class UnknownThreadDaemon(FakeCodexDaemon):
    """Answers thread/read with an error for the threads in `unknown` (a deleted thread)."""

    def __init__(self, path, unknown=(), **kw):
        self.unknown = unknown
        super().__init__(path, **kw)

    def reply(self, conn, msg):
        p = msg.get("params") or {}
        if msg["method"] == "thread/read" and p.get("threadId") in self.unknown:
            self.calls.append((msg["method"], p))
            data = json.dumps({"id": msg["id"], "error": {"message": "no such thread"}}).encode()
            conn.sendall(bytes([0x81, len(data)]) + data)
            return
        return super().reply(conn, msg)


class UnknownThreadTest(CodexTurnBase):
    runs = HungDaemonPoolTest.runs

    def test_a_thread_the_daemon_doesnt_know_isnt_live_and_the_rest_are_asked(self):
        daemon = UnknownThreadDaemon(self.sock, unknown=("th-0",))
        self.addCleanup(daemon.stop)
        self.runs(3)
        rows = self.ra.live_workers("codex", "default")
        self.assertEqual(sorted(r["name"] for r in rows), ["c1", "c2"])  # their turns run
        self.assertFalse(any(r.get("unsure") for r in rows))




class ClosingMarkerStartTest(CloseBase):
    def test_close_writes_a_start_time_that_tell_checks(self):
        d = self.worker()
        seen = {}

        def stop(meta, d_):
            with open(os.path.join(d_, self.ra.CLOSING_MARK)) as f:
                seen["pid"], seen["start"] = f.read().split("\n")[:2]  # then its pid namespace
            return " (stand-in)", True

        with mock.patch.object(self.ra, "codex_stop_turn", stop):
            self.close()
        self.assertEqual(seen["pid"], str(os.getpid()))
        self.assertTrue(seen["start"])  # not empty: tell has something to compare
        self.assertEqual(seen["start"], self.ra.proc_start(os.getpid()))

    def test_proc_start_says_when_a_process_started(self):
        self.assertTrue(self.ra.proc_start(os.getpid()))
        self.assertEqual(self.ra.proc_start(2 ** 22 + 99), "")

    def test_a_marker_with_a_start_time_is_checked_against_the_process(self):
        d = self.worker()
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        with open(mark, "w") as f:
            f.write("%d\n%s" % (os.getpid(), self.ra.proc_start(os.getpid())))
        self.assertTrue(self.ra.closing_in_progress(d))
        with open(mark, "w") as f:  # another start time: the pid was reused
            f.write("%d\nnot the start time" % os.getpid())
        self.assertFalse(self.ra.closing_in_progress(d))

    def test_a_start_time_that_cant_be_read_leaves_a_live_close_holding(self):
        """`ps` won't run inside a macOS sandbox (setuid), where a worker's `tell` runs."""
        d = self.worker()
        mark = os.path.join(d, self.ra.CLOSING_MARK)
        with open(mark, "w") as f:
            f.write("%d\nSat Dec 19 16:47:01 2026" % os.getpid())
        with mock.patch.object(self.ra, "proc_start", lambda pid: ""):
            self.assertTrue(self.ra.closing_in_progress(d))
        self.assertTrue(os.path.exists(mark))  # and the marker is not deleted for everyone
        with mock.patch.object(self.ra, "proc_start", lambda pid: ""), \
                mock.patch.object(self.ra, "pid_alive", lambda pid: False):
            self.assertFalse(self.ra.closing_in_progress(d))  # a dead pid still clears it

    def test_proc_start_reads_a_name_that_is_not_utf_8(self):
        proc = os.path.join(self.tmp.name, "proc")
        os.makedirs(os.path.join(proc, "123"))
        fields = ["S", "1", "123", "123", "0", "-1", "4194560", "1", "0", "0", "0", "1", "2", "0", "0",
                  "20", "0", "1", "0", "987654", "1000", "2"]
        with open(os.path.join(proc, "123", "stat"), "wb") as f:
            # A non-ASCII name cut at 15 bytes can end in the middle of a character.
            f.write(b"123 (\xc3\xa9\xe2\x82) " + " ".join(fields).encode() + b"\n")
        with mock.patch.object(self.ra, "PROC", proc):
            self.assertEqual(self.ra.proc_start(123), "987654")
            with open(os.path.join(proc, "123", "stat"), "wb") as f:
                f.write(b"123 (x) S 1 2 3 \xff\xfe\n")  # too short, and not text: no start time
            self.assertEqual(self.ra.proc_start(123), "")
            with open(os.path.join(proc, "123", "stat"), "wb") as f:  # a field that isn't ASCII
                f.write(b"123 (x) " + b" ".join([b"S"] + [b"1"] * 18 + [b"\xff"]) + b"\n")
            self.assertEqual(self.ra.proc_start(123), "")

    def test_proc_start_reads_the_ticks_from_proc_on_linux(self):
        proc = os.path.join(self.tmp.name, "proc")
        os.makedirs(os.path.join(proc, "123"))
        # comm holds spaces and a parenthesis; field 22 (starttime) is 987654.
        fields = ["S", "1", "123", "123", "0", "-1", "4194560", "1", "0", "0", "0", "1", "2", "0", "0",
                  "20", "0", "1", "0", "987654", "1000", "2"]
        with open(os.path.join(proc, "123", "stat"), "w") as f:
            f.write("123 (a b) c) " + " ".join(fields) + "\n")
        with mock.patch.object(self.ra, "PROC", proc):
            self.assertEqual(self.ra.proc_start(123), "987654")
            with mock.patch.object(self.ra.subprocess, "Popen") as popen:
                self.assertEqual(self.ra.proc_start(124), "")  # no such process
                popen.assert_not_called()  # and ps is not asked on a system with /proc
        with mock.patch.object(self.ra, "PROC", os.path.join(self.tmp.name, "no-proc")), \
                mock.patch.object(self.ra.subprocess, "Popen") as popen:
            popen.return_value.__enter__.return_value.communicate.return_value = ("Sat Dec 19\n", "")
            self.assertEqual(self.ra.proc_start(123), "Sat Dec 19")
            self.assertEqual(popen.call_args.kwargs["env"]["LC_ALL"], "C")
            self.assertEqual(popen.call_args.kwargs["env"]["TZ"], "UTC0")


if __name__ == "__main__":
    unittest.main()
