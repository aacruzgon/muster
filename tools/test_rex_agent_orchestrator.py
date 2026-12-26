"""Tests that a worker says which agent orchestrates it (#522): `spawn` finds the Muster id of the
agent that runs it (MUSTER_AGENT, else its Claude or Antigravity session's name, on this machine's
name in Muster), and gives it to the worker as MUSTER_ORCHESTRATOR on every `muster` call made as
it, from the claim on, since the first request records the agent. `--host` passes the id to the
other machine, which can't know it. Neither Muster, Rex nor SSH is called."""

import argparse
import json
import os
import re
import sys
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

CLEAR = ("XDG_CONFIG_HOME", "REX_AGENT_RUN", "CLAUDE_CODE_MESSAGING_SOCKET", "ANTIGRAVITY_AGENT")


class Stop(Exception):
    pass


class Base(launch.Base):
    def setUp(self):
        super().setUp()
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        # Every MUSTER_* setting too: CI has its own for the Rust tests (MUSTER_SURREAL_BIN).
        for k in [k for k in os.environ if k in CLEAR or k.startswith("MUSTER_")]:
            del os.environ[k]
        self.machine("pc")
        self.session()

    def machine(self, name):
        """This machine's name in Muster; None for no Muster config."""
        d = os.path.join(self.tmp.name, ".config", "muster")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "config.toml"), "w") as f:
            f.write('machine = "%s"\n' % name if name else "")

    def session(self, claude=None, agy=None):
        for fn, rec in (("own_claude_session", claude), ("own_agy_session", agy)):
            p = mock.patch.object(self.ra, fn, lambda rec=rec: rec)
            p.start()
            self.addCleanup(p.stop)

    def ident(self, orchestrator=None, kind="claude"):
        want = {"MUSTER_AGENT_KIND": kind, "MUSTER_LAUNCHER": "rex-agent", "MUSTER_RUN": "w1"}
        return dict(want, MUSTER_ORCHESTRATOR=orchestrator) if orchestrator else want


class OrchestratorIdTest(Base):
    def test_a_claude_or_agy_session_by_its_name_on_this_machine(self):
        self.session(claude={"name": "alancruz-5e", "pid": 7})
        self.assertEqual(self.ra.orchestrator_id(), "pc:alancruz-5e")
        self.session(agy={"name": "agy-0011aabb"})
        self.assertEqual(self.ra.orchestrator_id(), "pc:agy-0011aabb")

    def test_muster_agent_comes_first_as_the_orchestrators_own_calls_use_it(self):
        self.session(claude={"name": "alancruz-5e", "pid": 7})
        os.environ["MUSTER_AGENT"] = "orch"
        self.assertEqual(self.ra.orchestrator_id(), "pc:orch")
        self.assertEqual(self.ra.orchestrator_agent({})[0], "orch")

    def test_none_where_there_is_no_agent_to_name(self):
        self.assertIsNone(self.ra.orchestrator_id())  # a plain shell
        self.session(claude={"name": None, "pid": 7})
        self.assertIsNone(self.ra.orchestrator_id())

    def test_none_for_a_name_the_cli_would_refuse_on_every_call(self):
        for bad in ("two words", "-x", "a" * 49, "caf\u00e9", "x\n"):
            self.session(claude={"name": bad, "pid": 7})
            self.assertIsNone(self.ra.orchestrator_id(), bad)
        self.session(claude={"name": "fine", "pid": 7})

    def test_none_without_this_machines_name_in_muster(self):
        self.session(claude={"name": "fine", "pid": 7})
        self.machine(None)
        # Not left to the pattern, which refuses "None:fine" only for its capital.
        with mock.patch.object(self.ra, "MUSTER_AGENT_ID", re.compile(".+")):
            self.assertIsNone(self.ra.orchestrator_id())

    def test_a_spawn_over_host_names_the_one_that_was_passed(self):
        self.session(claude={"name": "someone-here", "pid": 7})
        a = argparse.Namespace(orchestrator="mac:alancruz-5e", orchestrator_muster="mac:orch")
        self.assertEqual(self.ra.orchestrator_id(a), "mac:orch")
        # An older rex-agent on the other machine passes none: not this machine's to guess.
        a.orchestrator_muster = None
        self.assertIsNone(self.ra.orchestrator_id(a))


class WorkerTest(Base):
    def spawned(self, *argv):
        """`rex-agent spawn --task p-1 ...`, stopped after the claim: the MUSTER_* environment of
        each `muster` call made, by its subcommand."""
        ra, calls = self.ra, {}

        def run(cmd, **kw):
            words = [x for x in cmd[1:] if not x.startswith("--")]
            calls[words[0]] = {k: v for k, v in kw["env"].items() if k.startswith("MUSTER_")}
            out = {"task": "p-1", "token": "t", "epoch": 1, "lease_until": "x"}
            return argparse.Namespace(args=cmd, returncode=0, stdout=json.dumps(out).encode(),
                                      stderr=b"")

        def stop(*a):
            raise Stop

        with mock.patch.object(sys, "argv", ["rex-agent", "spawn", "-s", "session:s", "-n", "w1",
                                             "--task", "p-1"] + list(argv)), \
                mock.patch.object(ra.subprocess, "run", run), \
                mock.patch.object(ra, "_spawn", stop), \
                mock.patch.object(ra, "quota_guard", lambda *a, **k: None), \
                mock.patch.object(ra, "agy_bin", lambda: "/bin/agy"), \
                mock.patch.object(ra, "muster_release", lambda *a: None):
            with self.assertRaises(Stop):
                ra.main()
        return calls

    def test_the_claim_already_names_it_as_it_records_the_agent(self):
        self.session(claude={"name": "alancruz-5e", "pid": 7})
        claim = self.spawned()["claim"]
        self.assertEqual(claim, dict(self.ident("pc:alancruz-5e"), MUSTER_AGENT="w1"))

    def test_so_does_an_agy_workers_once_its_kind_is_chosen(self):
        self.session(claude={"name": "alancruz-5e", "pid": 7})
        calls = self.spawned("--agent", "agy")
        want = dict(self.ident("pc:alancruz-5e", kind="agy"), MUSTER_AGENT="w1")
        self.assertEqual((calls["push"], calls["claim"]), (want, want))

    def test_a_spawn_from_a_plain_shell_names_none(self):
        self.assertEqual(self.spawned()["claim"], dict(self.ident(), MUSTER_AGENT="w1"))

    def test_the_orchestrators_own_orchestrator_is_never_passed_on(self):
        os.environ["MUSTER_ORCHESTRATOR"] = "mac:above"
        self.assertEqual(self.spawned()["claim"], dict(self.ident(), MUSTER_AGENT="w1"))

    def test_the_run_keeps_it_for_the_worker_and_every_later_call(self):
        _, meta = self.run_dir("w1", agent="claude", muster_kind="claude",
                               muster_orchestrator="mac:orch")
        self.assertEqual(self.ra.agent_ident("w1"), self.ident("mac:orch"))
        self.assertEqual(self.ra.codex_worker_env(self.ra.run_dir("w1"), meta)
                         ["MUSTER_ORCHESTRATOR"], "mac:orch")
        self.assertEqual(self.worker_env()["MUSTER_ORCHESTRATOR"], "mac:orch")

    def test_a_run_from_before_it_was_kept_names_none_whatever_its_pane_had(self):
        self.run_dir("w1", agent="claude")
        self.assertEqual(self.ra.agent_ident("w1"), self.ident())
        os.environ["MUSTER_ORCHESTRATOR"] = "mac:stray"
        self.assertNotIn("MUSTER_ORCHESTRATOR", self.worker_env())

    def worker_env(self):
        """The environment exec_worker starts w1's program with."""
        seen = {}
        with mock.patch.object(self.ra, "report_resume", lambda *a: False), \
                mock.patch.object(self.ra.os, "execvpe", lambda f, c, env: seen.update(env)):
            self.ra.exec_worker("w1", ["claude"])
        return seen

    def test_spawn_writes_it_in_the_run(self):
        self.ra._IDENT["w1"] = self.ident("mac:orch")
        a = argparse.Namespace(role=None, orchestrator=None, no_push=True, worktree=False,
                               permission_mode=None, codex_arg=None, agy_arg=None, split=False,
                               model=None, effort=None, autocompact=None, lean=False)

        def stop(*x, **k):
            raise Stop

        with mock.patch.object(self.ra, "share_root", lambda: self.tmp.name), \
                mock.patch.object(self.ra.shutil, "which", lambda n, *x: "/bin/" + n), \
                mock.patch.object(self.ra, "rex", lambda *x, **k: argparse.Namespace(
                    returncode=0, stdout=json.dumps({"block_ids": ["block:b"]}), stderr="")), \
                mock.patch.object(self.ra, "start_trust_watch", stop):  # once it wrote meta.json
            with self.assertRaises(Stop):
                self.ra._spawn(a, "session:s", "w1", self.ra.run_dir("w1"), "brief",
                               self.tmp.name, "claude", None, None, [], None, None, None, [])
        self.ra._IDENT.clear()
        self.assertEqual(self.ra.agent_ident("w1"), self.ident("mac:orch"))


class HostTest(Base):
    def forwarded(self, *args):
        seen = []
        with mock.patch.object(self.ra, "ssh_argv", lambda host, a: ["ssh"] + a), \
                mock.patch.object(self.ra, "qualified", lambda n: "macbook:" + n), \
                mock.patch.object(self.ra.os, "execvp", lambda f, a: seen.extend(a[1:])):
            self.ra.forward_to_host("debian", list(args))
        return seen

    def test_a_spawn_passes_this_machines_muster_name_not_rex_agents(self):
        self.machine("mac")
        self.session(claude={"name": "alancruz-5e", "pid": 7})
        got = self.forwarded("spawn", "--task", "p-1")
        self.assertEqual(got, ["spawn", "--orchestrator-muster", "mac:alancruz-5e",
                               "--orchestrator", "macbook:alancruz-5e",
                               "--orchestrator-pid", "7", "--orchestrator-agent", "claude",
                               "--task", "p-1"])
        # Who gets the reports doesn't change who orchestrates it.
        got = self.forwarded("spawn", "--task", "p-1", "--no-push")
        self.assertEqual(got, ["spawn", "--orchestrator-muster", "mac:alancruz-5e",
                               "--task", "p-1", "--no-push"])

    def test_a_brief_after_a_separator_still_parses_on_the_other_machine(self):
        self.machine("mac")
        for session in ({"claude": {"name": "o", "pid": 7}}, {"agy": {"name": "o"}}):
            self.session(**session)
            seen = []
            with mock.patch.object(sys, "argv", ["rex-agent"] + self.forwarded(
                    "spawn", "--task", "p-1", "--", "-brief")), \
                    mock.patch.object(self.ra, "cmd_spawn", seen.append):
                self.ra.main()
            a, = seen
            self.assertEqual((a.task_id, a.task, a.orchestrator_muster, a.orchestrator),
                             ("p-1", "-brief", "mac:o", "macbook:o"))

    def test_nothing_is_added_from_a_plain_shell_or_to_another_command(self):
        self.assertEqual(self.forwarded("spawn", "--task", "p-1"), ["spawn", "--task", "p-1"])
        self.session(claude={"name": "alancruz-5e", "pid": 7})
        self.assertEqual(self.forwarded("status"), ["status"])


if __name__ == "__main__":
    unittest.main()
