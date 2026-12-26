"""Tests of `rex-agent fanout` (GitHub #264), which keeps workers busy with a project's ready Muster
tasks: which task it hands out and which it passes over, when a worker's slot is free, what pauses
it, and what stopping and running it again leave alone. Muster, Rex and `spawn` are faked: a fake
spawn writes the run folder a real one would, so no worker ever starts."""

import argparse
import contextlib
import io
import json
import os
import subprocess
import sys
import threading
import time
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

CLEAR = ("REX_AGENT_RUN", "REX_SESSION", "REX_BLOCK", "CLAUDE_CODE_MESSAGING_SOCKET",
         "ANTIGRAVITY_AGENT", "XDG_CONFIG_HOME")
ORCH = {"name": "orch", "pid": 7, "agent": "claude"}


def stamp(at):
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at))


class Base(launch.Base):
    def setUp(self):
        super().setUp()
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        for k in [k for k in os.environ if k in CLEAR or k.startswith("MUSTER_")]:
            del os.environ[k]
        self.tasks, self.events, self.down = {}, {}, False  # the fake Muster
        self.spawned, self.closed, self.told, self.muster_agents = [], [], [], set()
        self.refuse = {}  # task: (exit status, stderr) of its spawn
        self.stuck_closes = 0  # how many `close`s fail
        self.lost = {}  # task: (exit status, stderr) of its next spawn, whose claim goes through
        self.claims, self.released, self.stuck_releases, self.stuck_claims = [], [], 0, 0
        self.prompts = {}  # worker: what Rex says it waits on, which its status doesn't say yet
        self.tabs, self.session, self.quota = 1, {"name": "orch", "pid": 7}, None
        for name, fake in {
                "muster": self.fake_muster, "session_layout": self.layout,
                "snapshot": self.snapshot,
                "claude_session": lambda **k: self.session,
                "quota_guard": self.quota_guard,
                "push_to_orchestrator": lambda d, meta, text: self.told.append(text)}.items():
            self.patch(name, fake)
        self.real_run = subprocess.run
        p = mock.patch.object(self.ra.subprocess, "run", self.run_command)
        p.start()
        self.addCleanup(p.stop)

    def patch(self, name, fake):
        p = mock.patch.object(self.ra, name, fake)
        p.start()
        self.addCleanup(p.stop)

    # ---- the fakes

    def layout(self, session):
        return None if self.tabs is None else ([{"window_id": str(i)} for i in range(self.tabs)], [])

    def snapshot(self, name):
        """As the real one: it records a prompt it is first to see, and says nothing of it."""
        d = self.ra.run_dir(name)
        if name in self.prompts and self.ra.load_status(d)["state"] == "working":
            self.ra.set_status(d, "blocked", message=self.prompts[name])
        return self.ra.load_status(d)

    def quota_guard(self, agent, acct, model, require):
        self.assertTrue(require)
        if self.quota:
            self.ra.die(self.quota)

    def fake_muster(self, args, agent=None, **kw):
        self.muster_agents.add(agent)
        words = [x for x in args if x != "--json"]
        answer = lambda obj: subprocess.CompletedProcess(args, 0, json.dumps(obj), "")
        if self.down:
            return subprocess.CompletedProcess(args, 6, "", "unreachable")
        if words[0] == "show":
            if words[1] not in self.tasks:
                return subprocess.CompletedProcess(args, 2, "", "not found")
            t = self.tasks[words[1]]
            if "--events" in words:
                return answer({"task": t, "events": self.events.get(words[1], [])})
            return answer({"task": t})
        if words[2:3] == ["claim"]:
            t = self.tasks[words[3]]
            self.claims.append(agent)
            if self.stuck_claims:
                self.stuck_claims -= 1
                return subprocess.CompletedProcess(args, 6, "", "unreachable")
            mine = {"agent": "mac:" + agent}
            if t["status"] != "open" and t.get("claim") != mine:
                return subprocess.CompletedProcess(args, 3, "", "held")
            t.update(status="in_progress", claim=mine)
            return answer({"task": words[3], "token": "tok-" + agent, "repeat": "already_yours"})
        if words[0] == "release":
            t = self.tasks[words[1]]
            self.assertEqual((t["claim"], kw["token"]), ({"agent": "mac:" + agent}, "tok-" + agent))
            if self.stuck_releases:
                self.stuck_releases -= 1
                return subprocess.CompletedProcess(args, 6, "", "unreachable")
            t.update(status="open", claim=None)
            self.released.append((agent, words[1]))
            return answer({})
        self.assertEqual(words[:3], ["--project", "p", "ready"])
        want = [words[i + 1] for i, x in enumerate(words) if x == "--label"]
        return answer({"tasks": [t for t in self.tasks.values() if t["status"] == "open"
                                 and set(want) <= set(t["labels"])]})

    def run_command(self, argv, **kw):
        if argv[:2] != [sys.executable, self.ra.SELF]:
            return self.real_run(argv, **kw)
        if argv[2] == "close" and self.stuck_closes:
            self.stuck_closes -= 1
            return subprocess.CompletedProcess(argv, 1, "", "No space left on device")
        if argv[2] == "close":
            self.closed.append(argv[3])
            self.ra.set_status(self.ra.run_dir(argv[3]), "closed")
            return subprocess.CompletedProcess(argv, 0, "closed %s" % argv[3], "")
        self.assertEqual(argv[2], "spawn")
        task, name = argv[argv.index("--task") + 1], argv[argv.index("--name") + 1]
        self.spawned.append((name, task))
        self.argv, self.stdin = argv, kw["input"]
        if task in self.lost:
            self.tasks[task].update(status="in_progress", claim={"agent": "mac:" + name})
            code, said = self.lost.pop(task)
            if code is None:
                raise subprocess.TimeoutExpired(argv, kw["timeout"])
            return subprocess.CompletedProcess(argv, code, "", said)
        if task in self.refuse:
            return subprocess.CompletedProcess(argv, self.refuse[task][0], "", self.refuse[task][1])
        self.tasks[task]["status"] = "in_progress"
        d, _ = self.run_dir(name, agent="claude")
        self.ra.write_claim(d, {"task": task, "token": "t", "agent": name})
        self.ra.set_status(d, "working")
        return subprocess.CompletedProcess(argv, 0, "{}", "")

    # ---- what the tests set up and do

    def task(self, *ids, **fields):
        for i in ids:
            self.tasks[i] = dict({"id": i, "status": "open", "labels": []}, **fields)

    def ends(self, name, status, state="done"):
        """The worker's turn ended, and its claim with it: its task is now STATUS."""
        d = self.ra.run_dir(name)
        claim = self.ra.live_claim(d)
        self.ra.end_claim(d, claim, "lost", state=(status, True))
        self.tasks[claim["task"]]["status"] = status
        self.ra.set_status(d, state)

    def later(self, seconds):
        """Moves the clock on."""
        now = time.time() + seconds
        p = mock.patch.object(self.ra.time, "time", lambda: now)
        p.start()
        self.addCleanup(p.stop)

    def fanout(self, *argv, save=True):
        """The state `rex-agent fanout --project p ARGV` writes, its tab not opened."""
        opened = []

        def rex(*args, **kw):
            opened.append(args)
            return subprocess.CompletedProcess(args, 0, "{}", "")

        with mock.patch.object(self.ra, "own_claude_session", lambda: self.session), \
                mock.patch.object(self.ra, "own_agy_session", lambda: None), \
                mock.patch.object(self.ra, "rex", rex), \
                mock.patch.object(self.ra, "fanout_running", lambda name: True), \
                mock.patch.object(sys, "argv", ["rex-agent", "fanout", "--project", "p", "-s",
                                                "session:s"] + list(argv)), \
                contextlib.redirect_stdout(io.StringIO()):
            self.ra.main()
        self.opened = opened
        name = argv[argv.index("--name") + 1] if "--name" in argv else None
        return self.ra.fanout_load(name or self.ra.fanout_names()[0])

    def look(self, f):
        with contextlib.redirect_stderr(io.StringIO()):
            return self.ra.fanout_pass(f)

    def names(self):
        return [t for _, t in self.spawned]


class HandOutTest(Base):
    def test_it_fills_its_slots_in_musters_order_and_no_more(self):
        self.task("p-3", "p-1", "p-2")
        f = self.fanout("--max", "2")
        self.look(f)
        self.look(f)
        self.assertEqual(self.spawned, [("fan-p-3", "p-3"), ("fan-p-1", "p-1")])
        self.assertEqual(f["status"]["key"], "full")

    def test_a_slot_is_free_once_its_worker_closed_its_task(self):
        self.task("p-1", "p-2", "p-3")
        f = self.fanout("--max", "2")
        self.look(f)
        self.ends("fan-p-1", "closed")
        self.look(f)
        self.assertEqual(self.names(), ["p-1", "p-2", "p-3"])

    def test_a_worker_whose_task_is_open_or_whose_turn_runs_keeps_its_slot(self):
        self.task("p-1", "p-2")
        f = self.fanout("--max", "1")
        self.look(f)
        self.ra.set_status(self.ra.run_dir("fan-p-1"), "done")  # its pull request waits for the merge
        self.look(f)
        self.ends("fan-p-1", "closed", state="working")  # closed its task, still writing its report
        self.look(f)
        self.assertEqual(self.names(), ["p-1"])

    def test_labels_it_skips_by_default_and_how_to_change_them(self):
        self.task("p-1", labels=["decision"])
        self.task("p-2", labels=["audit"])
        self.task("p-3", labels=["docs"])
        for argv, want in (((), ["p-3"]),
                           (("--label", "decision"), ["p-1"]),
                           (("--skip-label", "docs", "--skip-label", "audit"), ["p-1"]),
                           (("--skip-label", ""), ["p-1", "p-3"])):  # p-2 serves no run
            f = self.fanout("--max", "9", "--name", "f%d" % len(argv), *argv)
            got = []
            while True:
                t, _ = self.ra.fanout_next(f, got)
                if not t:
                    break
                got.append(t["id"])
            self.assertEqual(got, want, argv)

    def test_an_audit_is_taken_only_for_a_procedures_run_and_starts_at_its_branch(self):
        self.task("p-1", "p-2", labels=["audit"])
        self.patch("audited_run", lambda task, agent: {"pr": 1} if task == "p-2" else None)
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            self.fanout("--label", "audit")
        f = self.fanout("--label", "audit", "-w", "--base", "HEAD", "--max", "2")
        self.look(f)
        self.assertEqual(self.names(), ["p-2"])
        self.assertFalse([x for x in self.argv if x.startswith("--base")])

    def test_what_the_spawn_is_given(self):
        self.task("p-1")
        os.environ["MUSTER_TOKEN"] = "secret-token"
        os.makedirs(os.path.join(self.tmp.name, ".config", "muster"))
        with open(os.path.join(self.tmp.name, ".config", "muster", "config.toml"), "w") as c:
            c.write('machine = "pc"\n')
        f = self.fanout("--role", "quick", "-w", "--base", "main", "--lean", "be brief")
        self.look(f)
        for x in ("--role=quick", "--worktree", "--lean", "--base=main", "-"):
            self.assertIn(x, self.argv)
        said = dict(zip(self.argv, self.argv[1:]))
        self.assertEqual([said["--orchestrator" + k] for k in ("", "-pid", "-agent", "-muster")],
                         ["orch", "7", "claude", "pc:orch"])
        self.assertEqual(self.stdin, "be brief")
        self.assertNotIn("secret-token", json.dumps(f))

    def test_its_own_reads_are_neither_the_persons_nor_the_orchestrators(self):
        self.task("p-1")
        self.look(self.fanout())
        self.assertEqual(self.muster_agents, {"fanout-p"})
        self.assertEqual(self.ra.agent_ident("fanout-p")["MUSTER_LAUNCHER"], "rex-agent")


class HeldBackTest(Base):
    def restored(self, ends_in, actor="admin"):
        self.task("p-1", last_claim={"agent": "mac:w", "epoch": 1, "ended": "expired"})
        self.events["p-1"] = [
            {"verb": "claimed", "actor": {"agent": "mac:w"}},
            {"verb": "expired", "actor": {"system": actor},
             "before": {"claim": {"lease_until": stamp(time.time() + ends_in)}}},
            {"verb": "note_added", "actor": {"agent": "mac:w"}}]

    def test_a_task_a_restore_took_waits_until_its_lease_would_have_ended(self):
        self.restored(600)
        self.task("p-2")
        f = self.fanout("--max", "2")
        self.look(f)
        self.assertEqual(self.names(), ["p-2"])
        self.later(601)
        self.look(f)
        self.assertEqual(self.names(), ["p-2", "p-1"])

    def test_one_whose_lease_ran_out_is_handed_out(self):
        self.restored(600, actor="reaper")
        self.look(self.fanout())
        self.assertEqual(self.names(), ["p-1"])

    def test_one_whose_history_cant_be_read_is_left(self):
        self.restored(-600)
        self.events["p-1"][1]["before"] = {}
        self.look(self.fanout())
        self.assertEqual(self.names(), [])

    def test_a_task_a_live_worker_here_still_holds_is_left(self):
        # The Mac slept past the lease: the task is ready, and its worker about to renew.
        self.task("p-1")
        d, _ = self.run_dir("by-hand", agent="claude")
        self.ra.write_claim(d, {"task": "p-1", "token": "t", "agent": "by-hand"})
        self.ra.set_status(d, "done")
        f = self.fanout()
        self.look(f)
        self.assertEqual(self.names(), [])
        self.ra.set_status(d, "closed")
        self.look(f)
        self.assertEqual(self.names(), ["p-1"])


class EndedWorkerTest(Base):
    def test_a_finished_workers_tab_is_closed_once_its_hooks_had_time(self):
        self.task("p-1")
        f = self.fanout()
        self.look(f)
        self.ends("fan-p-1", "closed")
        self.look(f)
        self.assertEqual(self.closed, [])
        self.later(self.ra.FANOUT_SETTLE_SECONDS + 1)
        self.look(f)
        self.assertEqual((self.closed, f["workers"]), (["fan-p-1"], []))

    def test_a_close_that_fails_is_tried_three_times(self):
        for fails, closed in ((2, ["fan-f2-1"]), (3, [])):
            self.task("p-1")
            f = self.fanout("--name", "f%d" % fails)
            self.look(f)
            name = self.spawned[-1][0]
            self.ends(name, "closed")
            self.later(999)
            self.stuck_closes = fails
            for left in (1, 1, 0):
                self.look(f)
                self.assertEqual(len(f["workers"]), left)
            self.assertEqual(self.closed, closed)
            self.closed.clear()

    def test_keep_tabs_leaves_it(self):
        self.task("p-1")
        f = self.fanout("--keep-tabs")
        self.look(f)
        self.ends("fan-p-1", "closed")
        self.later(999)
        self.look(f)
        self.assertEqual((self.closed, f["workers"]), ([], []))

    def test_a_task_that_came_back_isnt_handed_out_again_and_is_told_once(self):
        self.task("p-1")
        f = self.fanout()
        self.look(f)
        self.ends("fan-p-1", "open", state="exited")
        self.look(f)
        self.look(f)
        self.assertEqual(self.names(), ["p-1"])
        self.assertEqual(len(self.told), 1)
        self.assertIn("p-1 came back from fan-p-1", self.told[0])
        # Run again, it is a new fanout: the person who ran it wants the task tried.
        self.look(self.fanout())
        self.assertEqual(self.spawned[1:], [("fan-p-1.2", "p-1")])

    def test_one_given_back_to_its_procedures_run_may_be_handed_out_when_ready(self):
        self.task("p-1")
        f = self.fanout()
        self.look(f)
        self.ends("fan-p-1", "open", state="closed")
        self.tasks["p-1"]["status"] = "waits"  # open, but not ready: the run is past its work step
        real = self.ra.muster_task
        self.patch("muster_task", lambda *a, **k: dict(real(*a, **k), status="open"))
        self.look(f)
        self.tasks["p-1"]["status"] = "open"  # sent back
        self.look(f)
        self.assertEqual((self.names(), self.told), (["p-1", "p-1"], []))

    def test_a_blocked_worker_frees_its_slot_and_keeps_its_tab(self):
        self.task("p-1", "p-2", "p-3")
        f = self.fanout("--max", "2")
        self.look(f)
        self.ends("fan-p-1", "blocked")
        self.later(999)
        self.look(f)
        self.assertEqual((self.names(), self.closed), (["p-1", "p-2", "p-3"], []))

    def test_blocked_holds_slot_keeps_it(self):
        self.task("p-1", "p-2")
        f = self.fanout("--max", "1", "--blocked-holds-slot")
        self.look(f)
        self.ends("fan-p-1", "blocked")
        self.look(f)
        self.assertEqual((self.names(), f["status"]["key"]), (["p-1"], "full"))

    def test_as_many_blocked_workers_as_slots_pause_it(self):
        self.task("p-1", "p-2")
        f = self.fanout("--max", "1")
        self.look(f)
        self.ends("fan-p-1", "blocked")
        self.look(f)
        self.look(f)
        self.assertEqual((self.names(), f["status"]["key"]), (["p-1"], "waiting"))
        self.assertEqual(len(self.told), 1)

    def test_an_answered_task_goes_to_a_new_worker_and_the_old_tab_closes(self):
        self.task("p-1")
        f = self.fanout()
        self.look(f)
        self.ends("fan-p-1", "blocked")
        self.look(f)
        self.tasks["p-1"]["status"] = "open"
        self.ra.set_status(self.ra.run_dir("fan-p-1"), "working")  # answered in its tab
        self.look(f)
        self.assertEqual(self.names(), ["p-1"], "left to the worker that was answered")
        self.ra.set_status(self.ra.run_dir("fan-p-1"), "done")
        self.look(f)
        self.assertEqual(self.spawned[1:], [("fan-p-1.2", "p-1")])
        self.assertEqual((self.closed, len(f["workers"])), (["fan-p-1"], 1))

    def test_so_does_one_whose_old_tab_has_died_since(self):
        self.task("p-1")
        f = self.fanout()
        self.look(f)
        self.ends("fan-p-1", "blocked")
        self.look(f)
        self.tasks["p-1"]["status"] = "open"
        self.ra.set_status(self.ra.run_dir("fan-p-1"), "exited")
        self.look(f)
        self.assertEqual((self.names(), self.told), (["p-1", "p-1"], []))


class PromptTest(Base):
    def setUp(self):
        super().setUp()
        self.task("p-1")
        self.f = self.fanout()
        self.look(self.f)

    def test_a_prompt_its_own_look_found_is_told_once_if_nobody_answers_it(self):
        self.prompts["fan-p-1"] = "trust this folder (answer in the pane)"
        self.look(self.f)
        self.assertEqual(self.told, [], "rex-agent answers a trust prompt itself")
        self.later(self.ra.FANOUT_PROMPT_SECONDS + 1)
        self.look(self.f)
        self.look(self.f)
        self.assertEqual(len(self.told), 1)
        self.assertIn("fan-p-1 on p-1, that is blocked: trust this folder", self.told[0])

    def test_one_answered_meanwhile_isnt_told_and_the_next_one_is(self):
        self.prompts["fan-p-1"] = "trust this folder"
        self.look(self.f)
        self.prompts.clear()
        self.ra.set_status(self.ra.run_dir("fan-p-1"), "working")
        self.later(999)
        self.look(self.f)
        self.assertEqual(self.told, [])
        self.prompts["fan-p-1"] = "run a command?"
        self.look(self.f)
        self.later(999)
        self.look(self.f)
        self.assertEqual(len(self.told), 1)

    def test_one_the_workers_hook_reported_isnt_told_again(self):
        self.ra.set_status(self.ra.run_dir("fan-p-1"), "blocked", message="run a command?")
        self.look(self.f)
        self.later(999)
        self.look(self.f)
        self.assertEqual(self.told, [])


class PauseTest(Base):
    def paused(self, key, told, *argv):
        self.task("p-1")
        f = self.fanout(*argv)
        self.look(f)
        self.look(f)
        self.assertEqual((self.names(), f["status"]["key"], len(self.told)), ([], key, told))
        return f

    def test_a_used_up_account(self):
        self.quota = "claude account default: weekly at 95%"
        f = self.paused("quota", 1)
        self.assertIn("weekly at 95%", self.told[0])
        self.quota = None
        self.look(f)
        self.assertEqual(self.names(), ["p-1"])

    def test_a_session_full_of_tabs(self):
        self.tabs = self.ra.config()["max_windows"]
        f = self.paused("tabs", 1)
        self.tabs -= 1
        self.look(f)
        self.assertEqual(self.names(), ["p-1"])

    def test_rex_that_cant_be_asked(self):
        self.tabs = None
        self.paused("rex", 0)

    def test_an_orchestrator_that_is_gone(self):
        self.task("p-1")
        f = self.fanout()
        self.session = None
        self.look(f)
        self.assertEqual((self.names(), f["status"]["key"]), ([], "alone"))
        self.session = {"name": "orch"}
        self.look(f)
        self.assertEqual(self.names(), ["p-1"])

    def test_a_server_that_doesnt_answer_frees_no_slot(self):
        self.task("p-1", "p-2")
        f = self.fanout("--max", "1")
        self.look(f)
        self.ends("fan-p-1", "closed")
        self.down = True
        self.look(f)
        self.assertEqual([w["name"] for w in f["workers"]], ["fan-p-1"])
        self.assertEqual((self.names(), self.told, f["status"]["key"]), (["p-1"], [], "full"))

    def test_a_full_pool_waits_without_a_failed_spawn(self):
        self.patch("codex_policy", lambda m, e, c: ("sol", e))
        self.patch("try_reserve_pool", lambda *a: (None, "the codex pool allows 1", False))
        self.paused("pool", 0, "--agent", "codex")

    def test_three_failed_spawns_in_a_row_pause_it_and_one_is_tried_later(self):
        self.task("p-1", "p-2", "p-3", "p-4")
        for t in self.tasks:
            self.refuse[t] = (1, "rex-agent: claimed %s as x\nrex-agent: rex window failed: no\n"
                                 "rex-agent: released %s" % (t, t))
        f = self.fanout("--max", "4")
        self.look(f)
        self.look(f)
        self.assertEqual((self.names(), f["workers"]), (["p-1", "p-2", "p-3"], []))
        self.assertEqual(len(self.told), 1)
        self.assertIn("rex window failed: no", self.told[0])
        self.later(self.ra.FANOUT_RETRY_SECONDS + 1)
        self.look(f)
        self.assertEqual(self.names(), ["p-1", "p-2", "p-3", "p-1"])

    def test_a_task_taken_meanwhile_is_no_failure(self):
        self.task("p-1", "p-2", "p-3", "p-4")
        for t in ("p-1", "p-2", "p-3"):
            self.refuse[t] = (3, "rex-agent: couldn't claim %s: held (exit 3, x)" % t)
        f = self.fanout("--max", "4")
        self.look(f)
        self.assertEqual((self.names()[-1], f["fails"], f["status"]["key"]), ("p-4", 0, "empty"))

    def test_a_bad_command_line_is_one_though_its_exit_is_2_too(self):
        self.task("p-1")
        self.refuse["p-1"] = (2, "usage: rex-agent\nrex-agent spawn: error: no such option")
        f = self.fanout()
        self.look(f)
        self.assertEqual(f["fails"], 1)

    def test_a_claim_with_no_answer_is_tried_again_under_the_same_name(self):
        self.task("p-1", "p-2")
        self.refuse["p-1"] = (6, "rex-agent: couldn't claim p-1: no answer (exit 6, x)")
        f = self.fanout()
        self.look(f)
        self.look(f)
        self.assertEqual(self.spawned, [("fan-p-1", "p-1")] * 2)
        self.assertEqual((f["fails"], f["status"]["key"]), (0, "server"))
        self.assertEqual(self.told, [])

    def test_exit_6_is_no_failure_whatever_it_says(self):
        self.task("p-1", "p-2")
        self.refuse["p-1"] = (6, "rex-agent: couldn't list the tasks it holds")
        f = self.fanout("--max", "2")
        self.look(f)
        self.assertEqual((self.names(), f["fails"], f["failed"]), (["p-1"], 0, {}))

    def test_a_task_whose_spawn_failed_is_left_for_half_an_hour(self):
        self.task("p-1", "p-2")
        self.refuse["p-1"] = (1, "rex-agent: rex window failed: no")
        f = self.fanout("--max", "2")
        self.look(f)
        self.look(f)
        self.assertEqual((self.names(), f["fails"]), (["p-1", "p-2"], 0))
        self.later(self.ra.FANOUT_RETRY_SECONDS + 1)
        self.look(f)
        self.assertEqual(self.names(), ["p-1", "p-2", "p-1"])


class LostClaimTest(Base):
    """A spawn that failed after its claim went through: the task is in progress, held by the
    worker's name, and no longer ready, with no worker."""

    def lose(self, code, said="", *argv):
        self.task("p-1", "p-2")
        self.lost["p-1"] = (code, said)
        f = self.fanout("--max", "1", *argv)
        self.look(f)
        return f

    def gives_back(self, code):
        f = self.lose(code, "rex-agent: couldn't claim p-1: no answer; a claim may have committed")
        self.assertEqual(self.spawned, [("fan-p-1", "p-1")], "no other task takes the slot")
        self.look(f)
        self.assertEqual(self.spawned[1:], [("fan-p-1", "p-1")])
        self.assertEqual((self.released, f["unsure"]), ([("fan-p-1", "p-1")], {}))
        self.look(f)  # the worker's own claim, under that same name, is no lost one
        self.assertEqual(len(self.released), 1)

    def test_its_next_look_gives_the_claim_back_and_starts_the_worker(self):
        self.gives_back(6)

    def test_so_it_does_when_the_spawn_was_killed_after_15_minutes(self):
        self.gives_back(None)

    def test_one_whose_answer_was_no_json_or_that_couldnt_release_it_is_given_back_too(self):
        for code, name in ((9, "p"), (1, "q")):
            self.spawned.clear()
            self.released.clear()
            f = self.lose(code, "rex-agent: whatever it says", "--name", name)
            self.assertEqual(self.released, [("fan-%s-1" % name, "p-1")])
            self.assertEqual((self.names(), f["fails"]), (["p-1", "p-2"], 0))
            self.ra.set_status(self.ra.run_dir("fan-%s-2" % name), "closed")

    def test_a_worktree_it_left_doesnt_keep_the_task(self):
        # The branch agent/fan-p-1 exists, so a spawn under that name would be refused.
        f = self.lose(None)
        f["options"]["spawn"] = ["--worktree"]
        real = self.real_run
        self.real_run = lambda argv, **kw: subprocess.CompletedProcess(
            argv, 0 if argv[-1].endswith("/fan-p-1") else 1, "", "")
        self.addCleanup(setattr, self, "real_run", real)
        self.look(f)
        self.assertEqual(self.spawned[1:], [("fan-p-1.2", "p-1")])

    def test_it_is_given_back_while_the_fanout_is_paused(self):
        f = self.lose(None)
        self.quota = "weekly at 95%"
        self.look(f)
        self.assertEqual((self.tasks["p-1"]["status"], f["status"]["key"]), ("open", "quota"))

    def test_it_tries_until_muster_answers(self):
        f = self.lose(6, "no answer")
        self.down = True
        self.look(f)
        self.down, self.stuck_releases = False, 1
        self.quota = "weekly at 95%"
        self.look(f)
        self.assertEqual((self.released, f["unsure"]), ([], {"p-1": "fan-p-1"}))
        self.look(f)
        self.assertEqual((self.released, f["unsure"]), ([("fan-p-1", "p-1")], {}))

    def test_it_keeps_one_whose_claim_got_no_answer_this_time_either(self):
        f = self.lose(6, "no answer")
        self.quota = "weekly at 95%"
        self.stuck_claims = self.ra.MUSTER_CLAIM_TRIES
        with mock.patch.object(self.ra.time, "sleep", lambda s: None):
            self.look(f)
        self.assertEqual((self.released, f["unsure"]), ([], {"p-1": "fan-p-1"}))

    def test_a_fanout_run_again_takes_it_up(self):
        self.lose(6, "no answer")
        self.look(self.fanout("--max", "1"))
        self.assertEqual(self.released, [("fan-p-1", "p-1")])

    def test_so_does_one_that_died_under_its_spawn(self):
        self.task("p-1", "p-2")
        f = self.fanout("--max", "1")
        f["workers"].append({"name": "fan-p-1", "task": "p-1", "at": time.time()})
        self.tasks["p-1"].update(status="in_progress", claim={"agent": "mac:fan-p-1"})
        self.look(f)
        self.assertEqual((self.released, self.names()), ([], []), "that spawn may still run")
        self.later(self.ra.FANOUT_SPAWN_GRACE + 1)
        self.look(f)
        self.look(f)
        self.assertEqual(self.released, [("fan-p-1", "p-1")])

    def test_somebody_elses_claim_is_left_alone(self):
        for holder in ("mac:other", "pc:fan-p-1"):
            self.quota = None
            f = self.lose(6, "no answer")
            self.tasks["p-1"]["claim"] = {"agent": holder}
            self.quota = "weekly at 95%"  # so that the look only gives back
            self.look(f)
            self.assertEqual((self.released, f["unsure"]), ([], {}))
            self.assertEqual(self.tasks["p-1"]["claim"], {"agent": holder})
        self.assertEqual(self.claims, ["fan-p-1"], "it asks only for a claim in the worker's name")

    def test_a_worker_that_runs_under_that_name_by_now_keeps_its_claim(self):
        f = self.lose(6, "no answer")
        self.run_dir("fan-p-1", agent="claude")  # spawned by hand meanwhile
        self.look(f)
        self.assertEqual((self.released, f["unsure"]), ([], {}))


class SameNameTest(Base):
    """A spawn claims before its run folder says it has a worker, and Muster gives an agent that
    claims its own task again the same claim: two spawns of one name must not run at once."""

    def spawn(self, during, *argv):
        """The real `spawn` of p-1 as fan-p-1 but for the worker: DURING runs where its worktree,
        seed copy and tab are made, after the claim and before meta.json."""
        def slow(a, session, name, d, task, cwd, agent, label, acct, acct_env, model, effort,
                 claim, started):
            during()
            started.append(True)

        argv = ["rex-agent", "spawn", "--name", "fan-p-1", "--session", "s", "--require-quota"] + (
            list(argv) or ["--task", "p-1", "--project", "p"])
        with mock.patch.object(self.ra, "_spawn", slow), mock.patch.object(sys, "argv", argv), \
                contextlib.redirect_stderr(io.StringIO()) as err:
            try:
                self.ra.main()
            except SystemExit as e:
                return e.code, err.getvalue()
        return 0, ""

    def test_a_lost_claim_isnt_given_back_under_a_spawn_that_has_it(self):
        self.task("p-1")
        self.lost["p-1"] = (6, "no answer")
        f = self.fanout()
        self.look(f)
        self.tasks["p-1"].update(status="open", claim=None)
        self.spawn(lambda: self.ra.fanout_give_back(f))
        self.assertEqual((self.tasks["p-1"]["status"], self.released), ("in_progress", []))
        self.assertEqual(f["unsure"], {"p-1": "fan-p-1"}, "it looks again")

    def test_a_second_spawn_is_refused_before_it_claims(self):
        self.task("p-1")
        self.ra.SPAWN_NAME_SECONDS = 0
        got = []
        self.spawn(lambda: got.append(self.spawn(lambda: self.fail("it started a worker"))))
        self.assertEqual((got[0][0], self.claims, self.released), (3, ["fan-p-1"], []))
        self.assertIn("another spawn of that name", got[0][1])

    def test_one_that_waited_for_the_first_is_refused_once_that_has_its_worker(self):
        self.task("p-1")
        real = self.ra.spawn_lock

        @contextlib.contextmanager
        def lock(name, wait):
            with real(name, wait) as mine:  # the first one is done by the time this one gets it
                self.run_dir(name, agent="claude")
                yield mine

        self.patch("spawn_lock", lock)
        self.assertEqual((self.spawn(lambda: self.fail("it started a worker"))[0], self.claims),
                         (3, []))

    def test_one_that_failed_leaves_the_name_free(self):
        self.task("p-1")
        for _ in range(2):
            with self.assertRaises(ValueError):
                self.spawn(lambda: int("no worker"))
        self.assertEqual(self.released, [("fan-p-1", "p-1")] * 2)

    def test_a_spawn_without_muster_takes_no_lock(self):
        with self.ra.spawn_lock("fan-p-1") as mine:
            self.assertTrue(mine)
            self.assertEqual(self.spawn(lambda: None, "a brief"), (0, ""))

    def test_two_fanouts_give_a_task_two_names(self):
        self.task("p-1")
        names = [self.ra.fanout_worker_name(self.fanout(*argv), "p-1") for argv in (
            (), ("--name", "p-audit"), ("--name", "x" * self.ra.FANOUT_NAME_MAX))]
        self.assertEqual(names[:2], ["fan-p-1", "fan-p-audit-1"])
        self.assertRegex(names[2] + "2345.2", self.ra.NAME_RE)  # task 12345, for the second time

    def test_a_second_try_is_no_other_fanouts_first(self):
        first = self.fanout()
        self.run_dir("fan-p-2", agent="claude")  # p's first worker for p-2
        other = self.fanout("--name", "p-2")
        self.assertEqual([self.ra.fanout_worker_name(f, "p-2") for f in (first, other)],
                         ["fan-p-2.2", "fan-p-2-2"])

    def test_a_worker_another_spawn_started_under_the_name_isnt_its_own(self):
        self.task("p-1")
        self.refuse["p-1"] = (3, "rex-agent: couldn't claim as fan-p-1: another spawn of that name")
        f, real = self.fanout(), self.ra.fanout_save

        def save(f):  # written down, and about to spawn
            real(f)
            if f["workers"]:
                self.run_dir("fan-p-1", agent="claude")

        self.patch("fanout_save", save)
        with contextlib.redirect_stderr(io.StringIO()):
            self.ra.fanout_spawn(f, self.tasks["p-1"])
        self.assertEqual((f["workers"], f["fails"], f["failed"]), ([], 0, {}))


class LoopTest(Base):
    def test_a_worker_cant_run_the_loop_either(self):
        f = self.fanout()
        os.environ["REX_AGENT_RUN"] = self.tmp.name
        self.patch("fanout_pass", lambda *a: True)  # done at once, had it run
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit):
            self.ra.cmd_fanout_run(argparse.Namespace(name=f["name"]))
        self.assertIn("only the orchestrator", err.getvalue())

    def test_its_spawns_get_no_claim_of_the_shell_it_was_started_from(self):
        f = self.fanout()
        os.environ.update(MUSTER_TASK="p-9", MUSTER_TOKEN="secret-token")
        seen = []
        self.patch("fanout_pass", lambda f, stop: seen.append(
            [k for k in ("MUSTER_TASK", "MUSTER_TOKEN") if k in os.environ]) or True)
        self.run_loop(f, lambda signals: None)
        self.assertEqual(seen, [[]])

    def test_a_loop_that_stops_gives_back_a_lost_claim(self):
        self.task("p-1")
        self.lost["p-1"] = (6, "no answer")
        self.run_loop(self.fanout(), lambda signals: signals[self.ra.signal.SIGTERM]())
        self.assertEqual(self.released, [("fan-p-1", "p-1")])
        self.assertNotIn("still claimed", self.told[-1])

    def test_one_it_couldnt_give_back_is_told_even_to_whoever_stopped_it(self):
        self.task("p-1")
        self.lost["p-1"] = (6, "no answer")
        f = self.fanout()

        def stop(signals):
            open(os.path.join(self.ra.fanout_dir("p"), "stop-asked"), "w").close()
            self.stuck_releases = 1
            signals[self.ra.signal.SIGTERM]()

        f = self.run_loop(f, stop)
        self.assertIn("still claimed, perhaps, with no worker", self.told[-1])
        self.assertIn("p-1 (as fan-p-1)", self.told[-1])
        with open(os.path.join(self.ra.fanout_dir("p"), "events.log")) as log:
            self.assertIn("p-1 (as fan-p-1)", log.read())
        self.assertEqual(f["unsure"], {"p-1": "fan-p-1"})

    def test_until_empty_waits_for_a_task_it_has_still_to_give_back(self):
        self.task("p-1")
        self.lost["p-1"] = (6, "no answer")
        f = self.fanout("--until-empty")
        self.look(f)
        self.stuck_releases = 1
        self.assertFalse(self.look(f), "done, though p-1 is about to be ready again")
        self.assertFalse(self.look(f))
        self.assertEqual(self.names(), ["p-1", "p-1"])

    def test_until_empty_ends_when_a_task_it_would_give_back_is_gone(self):
        self.task("p-1")
        self.lost["p-1"] = (6, "no answer")
        f = self.fanout("--until-empty")
        self.look(f)
        del self.tasks["p-1"]  # a restore from before it was created
        self.assertTrue(self.look(f))
        self.assertEqual((f["unsure"], self.claims, self.names()), ({}, [], ["p-1"]))
        with open(os.path.join(self.ra.fanout_dir("p"), "events.log")) as log:
            self.assertIn("p-1, which fan-p-1 may have claimed, doesn't exist any more", log.read())

    def test_so_it_does_when_a_workers_task_is_gone(self):
        # Its tab open, its pane gone, or closed by hand.
        for state, told in (("done", 1), ("exited", 1), ("closed", 0)):
            with self.subTest(state):
                name, self.told = "f-" + state, []
                self.task("p-1")
                f = self.fanout("--until-empty", "--name", name)
                self.look(f)
                self.ends("fan-%s-1" % name, "open", state=state)
                del self.tasks["p-1"]
                self.assertTrue(self.look(f))
                self.assertEqual((f["workers"], self.closed, len(self.told)), ([], [], told))
                if told:
                    self.assertIn("its task p-1 doesn't exist any more", self.told[0])
                    self.assertEqual("its tab is still open" in self.told[0], state == "done")

    def test_the_lock_is_one_names_alone(self):
        with self.ra.spawn_lock("fan-p-1") as one, self.ra.spawn_lock("fan-p-2") as other:
            self.assertEqual((one, other), (True, True))

    def test_whoever_stopped_it_isnt_told_when_nothing_is_left_claimed(self):
        def stop(signals):
            open(os.path.join(self.ra.fanout_dir("p"), "stop-asked"), "w").close()
            signals[self.ra.signal.SIGTERM]()

        self.run_loop(self.fanout(), stop)
        self.assertEqual(self.told, [])

    def test_looks_at_whether_it_runs_neither_stop_it_starting_nor_see_each_other(self):
        self.fanout()
        done, seen = [], []

        def probe():
            while not done:
                seen.append(self.ra.fanout_running("p"))

        probes = [threading.Thread(target=probe) for _ in range(2)]
        for t in probes:
            t.start()
        lost = 0
        try:
            time.sleep(0.2)
            self.assertEqual(set(seen), {False}, "a look took another for the loop")
            for _ in range(200):
                with self.ra.fanout_lock("p") as mine:
                    lost += not mine
        finally:
            done.append(True)
            for t in probes:
                t.join()
        self.assertEqual(lost, 0)

    def test_a_worker_cant_run_it(self):
        os.environ["REX_AGENT_RUN"] = self.tmp.name
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit):
            self.fanout()
        self.assertIn("only the orchestrator", err.getvalue())

    def test_the_guard_refuses_it_in_a_worker_and_leaves_text_that_names_it(self):
        for c in ("rex-agent fanout --project p", "rex-agent --host pc fanout --status",
                  "bash -c '~/.local/bin/rex-agent fanout-run p'"):
            self.assertIn("fanout", self.ra.guard_reason(c, self.tmp.name) or "", c)
        self.assertIsNone(self.ra.guard_reason("git commit -m 'rex-agent fanout'", self.tmp.name))
        self.assertIsNone(self.ra.guard_reason("rex-agent tell orch fanout", self.tmp.name))

    def test_it_opens_a_tab_of_its_own_with_no_secret_and_no_brief_on_its_command_line(self):
        self.fanout("a brief")
        args = self.opened[0]
        self.assertEqual(args[:5], ("window", "new", "-s", "session:s", "fanout-p"))
        self.assertIn("--focus=false", args)
        self.assertEqual(args[-2:], ("fanout-run", "p"))
        self.assertNotIn("a brief", args)

    def loop(self, f):
        a = argparse.Namespace(name=f["name"])
        signals = {}
        with mock.patch.object(self.ra.signal, "signal", lambda s, h: signals.update({s: h})), \
                contextlib.redirect_stderr(io.StringIO()):
            yield signals
            self.ra.cmd_fanout_run(a)

    def run_loop(self, f, sleep):
        """Runs the loop to its end; SLEEP(signals) is called each second it waits."""
        it = self.loop(f)
        signals = next(it)
        with mock.patch.object(self.ra.time, "sleep", lambda s: sleep(signals)):
            next(it, None)
        return self.ra.fanout_load(f["name"])

    def test_until_empty_stops_once_nothing_is_ready_or_at_work(self):
        self.task("p-1")
        f = self.fanout("--until-empty")
        sleeps = []

        def sleep(signals):
            sleeps.append(1)
            if len(sleeps) == 1:
                self.assertEqual(self.names(), ["p-1"])
                self.ends("fan-p-1", "closed")

            if len(sleeps) == self.ra.FANOUT_POLL_SECONDS + 1:  # the look after its turn ended
                self.assertEqual(self.closed, [])
                self.later(self.ra.FANOUT_SETTLE_SECONDS + 1)

        self.assertEqual(self.run_loop(f, sleep)["status"]["key"], "stopped")
        self.assertEqual(self.closed, ["fan-p-1"], "it doesn't leave the last one's tab open")
        self.assertIn("nothing it may hand out is ready", self.told[-1])

    def test_until_empty_waits_for_a_busy_worker_whose_task_may_free_others(self):
        self.task("p-1")
        f = self.fanout("--until-empty", "--max", "2")
        self.assertFalse(self.look(f))
        self.assertEqual(f["status"]["key"], "empty")
        self.ends("fan-p-1", "closed")
        self.task("p-2")
        self.assertFalse(self.look(f))
        self.assertEqual(self.names(), ["p-1", "p-2"])

    def test_until_empty_waits_for_a_once_blocked_worker_at_work_again(self):
        self.task("p-1")
        f = self.fanout("--until-empty", "--max", "2")
        self.look(f)
        self.ends("fan-p-1", "blocked")
        self.assertTrue(self.look(f), "only one that waits for a person is left")
        self.tasks["p-1"]["status"] = "open"
        self.ra.set_status(self.ra.run_dir("fan-p-1"), "working")  # answered in its tab
        self.assertFalse(self.look(f))

    def test_a_signal_stops_it_and_its_workers_go_on(self):
        self.task("p-1", "p-2")
        f = self.fanout("--max", "1")
        f = self.run_loop(f, lambda signals: signals[self.ra.signal.SIGHUP]())
        self.assertEqual(f["status"]["key"], "stopped")
        self.assertIn("fan-p-1", self.told[-1])
        self.assertEqual((self.closed, self.ra.load_status(self.ra.run_dir("fan-p-1"))["state"]),
                         ([], "working"))
        # Run again, it takes the worker up instead of starting another.
        self.look(self.fanout("--max", "1"))
        self.assertEqual(self.names(), ["p-1"])

    def test_a_look_that_fails_doesnt_end_it(self):
        f, looks = self.fanout(), []

        def bad(f, stop):
            looks.append(1)
            if len(looks) == 1:
                raise ValueError("boom")
            return True

        self.patch("fanout_pass", bad)
        self.run_loop(f, lambda signals: None)
        self.assertEqual(len(looks), 2)
        with open(os.path.join(self.ra.fanout_dir("p"), "events.log")) as log:
            self.assertIn("boom", log.read())

    def test_one_of_a_name_runs_at_a_time(self):
        f = self.fanout()
        with self.ra.fanout_lock("p") as mine:
            self.assertTrue(mine)
            self.assertTrue(self.ra.fanout_running("p"))
            err = io.StringIO()
            with contextlib.redirect_stderr(err), self.assertRaises(SystemExit):
                self.fanout()
            self.assertIn("already runs", err.getvalue())
        self.assertFalse(self.ra.fanout_running("p"))

    def test_stop_signals_only_the_locks_holder_and_waits_for_it(self):
        self.fanout()
        d = self.ra.fanout_dir("p")
        code = ("import fcntl, sys, time\nf = open(sys.argv[1] + '/lock', 'a')\n"
                "fcntl.flock(f, fcntl.LOCK_EX)\nprint('up', flush=True)\ntime.sleep(60)")
        p = subprocess.Popen([sys.executable, "-c", code, d], stdout=subprocess.PIPE, text=True)
        self.addCleanup(p.stdout.close)
        self.addCleanup(p.wait)
        self.addCleanup(p.kill)
        self.assertEqual(p.stdout.readline(), "up\n")
        # An earlier loop's file names a pid that another process has by now: this one.
        self.write_pid(d, os.getpid(), "Mon Jan  1 00:00:00 2024")
        sleeps = []

        def sleep(s):
            sleeps.append(s)
            self.write_pid(d, p.pid, self.ra.proc_start(p.pid))  # the new loop gets to write its own

        real = os.kill
        with mock.patch.object(self.ra.os, "kill", lambda pid, s: real(pid, s) if pid == p.pid
                               else self.fail("signalled %d" % pid)):
            with mock.patch.object(self.ra.time, "sleep", sleep), \
                    mock.patch.object(self.ra, "fanout_running", lambda n: p.poll() is None):
                with contextlib.redirect_stdout(io.StringIO()):
                    self.ra.fanout_stop(argparse.Namespace(name="p", project=None, label=[]), wait=20)
        self.assertTrue(sleeps)
        out = io.StringIO()
        self.assertEqual(p.wait(20), -15)
        with contextlib.redirect_stdout(out):  # its pid is stale now, and nobody is signalled
            with mock.patch.object(self.ra.os, "kill", lambda *a: self.fail("signalled")):
                self.ra.fanout_stop(argparse.Namespace(name="p", project=None, label=[]))
        self.assertIn("isn't running", out.getvalue())

    def write_pid(self, d, pid, start):
        with open(os.path.join(d, "pid"), "w") as f:
            f.write("%d %s\n" % (pid, start))

    def test_stop_signals_nobody_when_the_pid_isnt_the_loops(self):
        self.fanout()
        self.write_pid(self.ra.fanout_dir("p"), os.getpid(), "Mon Jan  1 00:00:00 2024")
        clock = iter(range(0, 10 ** 6, 5))
        err = io.StringIO()
        with self.ra.fanout_lock("p"), contextlib.redirect_stderr(err), \
                mock.patch.object(self.ra.time, "time", lambda: next(clock)), \
                mock.patch.object(self.ra.time, "sleep", lambda s: None), \
                mock.patch.object(self.ra.os, "kill", lambda *a: self.fail("signalled")), \
                self.assertRaises(SystemExit):
            self.ra.fanout_stop(argparse.Namespace(name="p", project=None, label=[]))
        self.assertIn("nothing was signalled", err.getvalue())

    def test_the_loop_writes_who_it_is(self):
        f, seen = self.fanout(), []
        self.patch("fanout_pass", lambda f, stop: seen.append(self.ra.fanout_pid("p")) or True)
        self.run_loop(f, lambda signals: None)
        self.assertEqual(seen, [os.getpid()])

    def test_status_shows_each_one(self):
        self.task("p-1")
        self.look(self.fanout())
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.ra.fanout_show(argparse.Namespace(name=None, project=None, label=[], json=True))
        got = json.loads(out.getvalue())[0]
        self.assertEqual((got["name"], got["running"], got["workers"]),
                         ("p", False, [{"name": "fan-p-1", "task": "p-1"}]))

    def test_host_passes_on_who_orchestrates(self):
        with mock.patch.object(self.ra, "ssh_argv", lambda h, args: args), \
                mock.patch.object(self.ra, "own_claude_session", lambda: self.session), \
                mock.patch.object(self.ra, "orchestrator_id", lambda a=None: "mac:orch"), \
                mock.patch.object(self.ra.os, "execvp") as run:
            self.ra.forward_to_host("pc", ["fanout", "--project", "p"])
        args = run.call_args[0][1]
        self.assertEqual(args[:3], ["fanout", "--orchestrator-muster", "mac:orch"])
        self.assertIn("--orchestrator-pid", args)


if __name__ == "__main__":
    unittest.main()
