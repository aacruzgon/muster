"""Tests of `rex-agent retask NAME ID` (muster-885), which moves a living worker to another Muster
task, and of "you no longer hold task X" reaching a worker once, never for a task closed as done.
Muster is a fake server in memory and Rex is never called: the pane, the delivery and the lease
keeper are faked. The script is loaded as a module with HOME and REX_AGENT_HOME in a temporary
folder (test_rex_agent_codex_launch.Base)."""

import argparse
import contextlib
import io
import json
import os
import stat
import subprocess
import sys
import unittest
from unittest import mock

import test_rex_agent_codex_launch as launch

NAME = "w-re"


class Muster:
    """The tasks of a fake musterd, and the calls made to it: `muster`'s stand-in."""

    def __init__(self):
        self.tasks = {"p-1": self.task("in_progress", NAME, "token-one"), "p-2": self.task("open")}
        self.calls = []
        self.inbox = []
        self.down = set()    # verbs that get no answer
        self.during = None   # run while a renewal is out, as another process would

    @staticmethod
    def task(status, holder=None, token=None, outcome=None):
        return {"status": status, "holder": holder, "token": token, "outcome": outcome}

    def close(self, tid, outcome="done"):
        self.tasks[tid] = self.task("closed", outcome=outcome)

    def block(self, tid):
        self.tasks[tid] = self.task("blocked")

    def verbs(self):
        return [c[0] for c in self.calls]

    def __call__(self, args, agent=None, task=None, token=None, stdin=None, timeout=0, bin=None,
                 ident=None, cwd=None):
        a = [x for x in args if x != "--json"]
        verb, tid = a[0], a[1] if len(a) > 1 else None
        self.calls.append((verb, tid, agent, token, stdin))
        done = lambda code, out=None, err="": subprocess.CompletedProcess(
            args, code, "" if out is None else out if isinstance(out, str) else json.dumps(out), err)
        if verb in self.down:
            return done(6, err="unreachable")
        if verb == "list":
            return done(0, {"tasks": [
                {"id": i, "claim": {"epoch": 1, "claimed_at": "2027-01-01T00:00:00Z"}}
                for i, t in self.tasks.items() if t["holder"] == agent]})
        if verb == "inbox":
            got, self.inbox = self.inbox, []
            return done(0, {"notices": got})
        t = self.tasks.get(tid)
        if t is None:
            return done(2, err="no such task")
        if verb == "claim":
            if t["holder"] == agent:
                return done(0, {"task": tid, "token": t["token"], "repeat": "already_yours",
                                "epoch": 1, "lease_until": "2027-01-01T00:00:00Z"})
            if t["status"] != "open":
                return done(3, err="held")
            t.update(status="in_progress", holder=agent, token="token-of-" + tid)
            return done(0, {"task": tid, "token": t["token"], "repeat": "new",
                            "lease_until": "2027-01-01T00:00:00Z"})
        if verb == "show" and "--brief" in a:
            return done(0, "# %s: the brief\n" % tid)
        if verb == "show":
            events = [{"verb": "claimed", "actor": {"agent": "mac:" + who}}
                      for who in t.get("claimers", [NAME])]
            events.append({"verb": t["status"], "actor": {"agent": "mac:orchestrator"}})
            return done(0, {"task": {"status": t["status"], "outcome": t["outcome"]},
                            "events": events})
        if verb in ("renew", "release", "close"):
            if self.during and verb == "renew":
                during, self.during = self.during, None
                during()
            if t["holder"] != agent or t["token"] != token:
                return done(4, err="lease lost")
            if verb == "release":
                t.update(status="open", holder=None, token=None)
            return done(0, {"lease_until": "2027-02-02T00:00:00Z"})
        return done(0, {})


class Base(launch.Base):
    agent = "claude"

    def setUp(self):
        super().setUp()
        self.muster = Muster()
        self.told, self.sent, self.keepers, self.killed = [], [], [], []
        self.setups = []
        self.keeper = None
        self.undeliverable = False
        self.d, self.meta = self.run_dir(NAME, agent=self.agent, audit_run={"task": "p-0",
                                                                            "branch": "b"})
        self.ra.write_claim(self.d, {"agent": NAME, "task": "p-1", "token": "token-one",
                                     "project": "p", "epoch": 1, "lease": "15m",
                                     "lease_until": "2027-01-01T00:00:00Z",
                                     "muster_bin": "/bin/muster"})
        self.ra.set_status(self.d, "done")
        for target, name, value in (
                (self.ra, "muster", self.muster),
                (self.ra, "muster_bin", lambda: "/bin/muster"),
                (self.ra, "pane_gone", lambda d, meta, grace=None: (False, meta)),
                (self.ra, "worker_liveness", lambda name, meta: "alive"),
                (self.ra, "ensure_lease_keeper", lambda d, name: False),
                (self.ra, "start_lease_keeper", lambda d, name: self.keepers.append(
                    self.claim()["task"])),
                (self.ra, "keeper_pid", lambda d, name: self.keeper),
                (self.ra.os, "kill", lambda pid, sig: self.killed.append((pid, sig))),
                (self.ra, "muster_notices_setup",
                 lambda d, name, claim, meta: self.setups.append(claim["task"])),
                (self.ra, "push_to_orchestrator", lambda d, meta, text: self.told.append(text)),
                (self.ra, "deliver", self.deliver)):
            patch = mock.patch.object(target, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        env = mock.patch.dict(os.environ)  # hooks set and read MUSTER_*
        env.start()
        self.addCleanup(env.stop)
        for key in ("REX_AGENT_RUN", "CLAUDE_ENV_FILE", "MUSTER_AGENT", "MUSTER_TASK",
                    "MUSTER_TOKEN", "MUSTER_PROJECT"):
            os.environ.pop(key, None)

    def deliver(self, target, text, **kw):
        if self.undeliverable:
            raise self.ra.DeliverError("no inbox")
        self.sent.append(text)
        self.asked_before_delivery = self.muster.verbs()
        return "%s: delivered" % target

    def no_lock(self):
        """As when the turn lock can't be had: what is left is the claim a turn's end read."""
        return mock.patch.object(self.ra, "turn_lock", lambda d: contextlib.nullcontext(True))

    def refused_meanwhile(self, act):
        """Runs ACT (a turn's end) with a retask tried inside it, which has to wait for the
        turn's end: (a stand-in that tries it once, the exit codes it got)."""
        got = []

        def during(*a, **k):
            if not got:
                got.append(None)
                got[0] = self.retask()[1]

        with mock.patch.object(self.ra, "TURN_LOCK_SECONDS", 0.2):
            act(during)
        return got

    def claim(self):
        return self.ra.read_json(os.path.join(self.d, "muster.json"))

    def file(self, name):
        with open(os.path.join(self.d, name)) as f:
            return f.read()

    def retask(self, task="p-2", release=False, brief=None, lease=None):
        """`rex-agent retask`: (its JSON, or None when it died; its exit code; what it said)."""
        a = argparse.Namespace(name=NAME, task_id=task, brief=brief, lease=lease, release=release)
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                self.ra.cmd_retask(a)
                code = 0
            except SystemExit as e:
                code = e.code
        return (json.loads(out.getvalue()) if code == 0 else None), code, err.getvalue()

    def hook(self, event, **data):
        """The worker's hook EVENT, and what it printed."""
        os.environ["REX_AGENT_RUN"] = self.d
        out = io.StringIO()
        with mock.patch.object(self.ra.sys, "stdin", io.StringIO(json.dumps(data))), \
                contextlib.redirect_stdout(out):
            self.ra.cmd_hook(argparse.Namespace(event=event))
        return out.getvalue()

    def push(self, number, text):
        """`rex-agent tell` of a push from musterd."""
        line = "[muster #%d] %s" % (number, text)
        return self.ra.tell_notices(NAME, line, lambda t: self.deliver(NAME, t))

    def notice(self, number, kind, task="p-1"):
        return {"number": number, "kind": kind, "task": task, "summary": "%s: %s" % (task, kind)}


class RetaskTest(Base):
    def test_a_worker_whose_task_was_merged_moves_to_the_next(self):
        self.muster.close("p-1")
        self.keeper = 4242
        got, code, err = self.retask(brief="Read the notes first.")
        self.assertEqual(code, 0, err)
        self.assertEqual((self.claim()["task"], self.claim()["token"]), ("p-2", "token-of-p-2"))
        self.assertNotIn("ended", self.claim())
        self.assertEqual((got["task"], got["previous"]),
                         ("p-2", {"task": "p-1", "claim": "its claim was already over"}))
        meta = self.ra.read_json(os.path.join(self.d, "meta.json"))
        self.assertEqual(meta["muster"]["task"], "p-2")
        self.assertNotIn("audit_run", meta, "a push mustn't be reported on the old task's run")
        self.assertIn("# p-2: the brief", self.file("task.md"))
        self.assertIn("Read the notes first.", self.file("task.md"))
        self.assertIn("export MUSTER_TASK=p-2\n", self.file("muster.env"))
        self.assertIn("export MUSTER_TOKEN=token-of-p-2\n", self.file("muster.env"))
        for name in ("muster.env", "muster.json"):
            self.assertEqual(stat.S_IMODE(os.stat(os.path.join(self.d, name)).st_mode), 0o600)
        self.assertEqual(self.killed, [(4242, 15)], "the old task's keeper is stopped")
        self.assertEqual(self.keepers, ["p-2"])
        self.assertEqual(self.setups, ["p-2"])
        self.assertEqual(self.ra.load_status(self.d)["state"], "working")
        [message] = self.sent
        self.assertIn("you now hold Muster task p-2 in place of p-1 (your claim on it was "
                      "already over)", message)
        self.assertIn("rex-agent muster show p-2 --json", message)
        self.assertNotIn("muster.env", message, "no compound command to source it")
        self.assertNotIn("token-of-p-2", message)
        self.assertEqual(self.told, [], "a task closed as done is not news")

    def test_a_task_that_cant_be_claimed_changes_nothing(self):
        self.muster.close("p-1")
        self.muster.tasks["p-2"] = Muster.task("in_progress", "another", "theirs")
        # The old claim's own end is recorded by the look at it; nothing else moves.
        self.ra.muster_renew(self.d, "prompt")
        before = self.file("muster.json"), self.file("meta.json")
        _, code, err = self.retask()
        self.assertEqual(code, 3, err)
        self.assertEqual((self.file("muster.json"), self.file("meta.json")), before)
        self.assertEqual((self.keepers, self.killed, self.sent, self.setups), ([], [], [], []))

    def test_a_task_that_cant_be_claimed_leaves_a_held_claim_held(self):
        del self.muster.tasks["p-2"]
        before = self.file("meta.json")
        _, code, err = self.retask(release=True)
        self.assertEqual(code, 2, err)
        self.assertEqual((self.claim()["task"], self.claim()["token"]), ("p-1", "token-one"))
        self.assertIsNone(self.claim().get("ended"))
        self.assertEqual(self.file("meta.json"), before)
        self.assertEqual(self.muster.tasks["p-1"]["holder"], NAME)
        self.assertEqual((self.keepers, self.killed, self.sent), ([], [], []))

    def test_a_task_still_held_is_not_dropped_unasked(self):
        _, code, err = self.retask()
        self.assertEqual(code, 1)
        self.assertIn("still holds p-1", err)
        self.assertNotIn("claim", self.muster.verbs())
        self.assertEqual(self.claim()["task"], "p-1")

    def test_release_gives_the_old_task_back_once_the_new_one_is_claimed(self):
        got, code, err = self.retask(release=True)
        self.assertEqual(code, 0, err)
        self.assertEqual(got["previous"], {"task": "p-1", "claim": "released"})
        self.assertEqual(self.muster.tasks["p-1"]["status"], "open")
        self.assertEqual(self.muster.tasks["p-2"]["holder"], NAME)
        verbs = self.muster.verbs()
        self.assertLess(verbs.index("claim"), verbs.index("release"))
        self.assertNotIn("release", self.asked_before_delivery,
                         "nothing slow between the swap and the message")
        self.assertIn("your claim on it is being given back", self.sent[0])
        release = self.muster.calls[verbs.index("release")]
        self.assertEqual((release[1], release[3]), ("p-1", "token-one"))
        self.assertIn("retasked to p-2", release[4])

    def test_a_server_that_doesnt_say_whether_the_old_task_is_held_changes_nothing(self):
        self.muster.down = {"renew"}
        _, code, err = self.retask(release=True)
        self.assertEqual(code, 6, err)
        self.assertNotIn("claim", self.muster.verbs())
        self.assertEqual(self.claim()["task"], "p-1")

    def test_a_brief_that_cant_be_read_gives_the_new_claim_back(self):
        self.muster.close("p-1")
        real = self.muster.__call__

        def no_brief(args, **kw):
            if "--brief" in args:
                return subprocess.CompletedProcess(args, 6, "", "unreachable")
            return real(args, **kw)

        with mock.patch.object(self.ra, "muster", no_brief):
            _, code, _ = self.retask()
        self.assertEqual(code, 6)
        self.assertEqual(self.muster.tasks["p-2"]["status"], "open")
        self.assertEqual((self.claim()["task"], self.sent, self.keepers), ("p-1", [], []))

    def test_a_claim_the_worker_made_itself_is_taken_over_and_never_given_back(self):
        self.muster.close("p-1")
        self.muster.tasks["p-2"] = Muster.task("in_progress", NAME, "its-own")
        with mock.patch.object(self.ra, "muster_brief",
                               side_effect=SystemExit(6)):
            _, code, _ = self.retask()
        self.assertEqual(code, 6)
        self.assertEqual(self.muster.tasks["p-2"]["holder"], NAME)
        got, code, err = self.retask()
        self.assertEqual(code, 0, err)
        self.assertEqual(self.claim()["token"], "its-own")

    def test_a_worker_that_is_closed_or_gone_is_refused(self):
        with mock.patch.object(self.ra, "pane_gone", lambda d, meta: (True, meta)):
            self.assertIn("no longer running", self.retask()[2])
        self.ra.set_status(self.d, "closed")
        self.assertIn("is closed", self.retask()[2])
        self.assertNotIn("claim", self.muster.verbs())

    def test_a_message_that_cant_be_delivered_is_given_to_the_caller(self):
        self.muster.close("p-1")
        self.undeliverable = True
        _, code, err = self.retask()
        self.assertEqual(code, 1)
        self.assertIn("p-2", self.claim()["task"])
        self.assertIn("you now hold Muster task p-2", err)

    def test_a_renewal_of_the_old_claim_doesnt_write_over_the_new_one(self):
        new = dict(self.claim(), task="p-2", token="token-of-p-2")
        for held in (True, False):
            self.ra.write_claim(self.d, dict(new, task="p-1", token="token-one"))
            self.muster.tasks["p-1"] = Muster.task("in_progress", NAME if held else "x", "token-one")
            self.muster.during = lambda: self.ra.write_claim(self.d, new)
            self.ra.muster_renew(self.d, "keeper")
            self.assertEqual(self.claim(), new, "held %s" % held)
            self.assertEqual(self.told, [], "held %s" % held)

    def test_a_worker_in_a_turn_is_refused_before_anything_is_asked(self):
        for state in ("working", "blocked"):
            self.ra.set_status(self.d, state)
            _, code, err = self.retask(release=True)
            self.assertEqual(code, 1, state)
            self.assertIn("in a turn", err)
        self.assertEqual(self.muster.calls, [])

    def test_a_turn_that_begins_while_muster_is_asked_stops_the_swap(self):
        self.muster.close("p-1")
        with mock.patch.object(self.ra, "muster_brief", lambda *a: (
                self.ra.set_status(self.d, "working"), "# brief\n")[1]):
            _, code, err = self.retask()
        self.assertEqual(code, 1, err)
        self.assertEqual(self.claim()["task"], "p-1")
        self.assertEqual(self.muster.tasks["p-2"]["status"], "open")
        self.assertEqual(self.sent, [])

    def test_a_turn_that_ends_during_the_notices_setup_leaves_the_worker_done(self):
        self.muster.close("p-1")
        states = []

        def setup(*a):
            states.append(self.ra.load_status(self.d)["state"])
            self.ra.set_status(self.d, "done", bump_turn=True)  # the new task's first turn ended

        with mock.patch.object(self.ra, "muster_notices_setup", setup):
            self.assertEqual(self.retask()[1], 0)
        self.assertEqual((states, self.ra.load_status(self.d)["state"]), (["working"], "done"))

    def test_a_worker_moved_while_muster_is_asked_keeps_its_new_pane(self):
        self.muster.close("p-1")

        def moved(*a):
            self.ra.write_json(os.path.join(self.d, "meta.json"),
                               dict(self.meta, block="block:new"))
            return "# brief\n"

        with mock.patch.object(self.ra, "muster_brief", moved):
            self.assertEqual(self.retask()[1], 0)
        self.assertEqual(self.ra.read_json(os.path.join(self.d, "meta.json"))["block"], "block:new")

    def test_a_look_for_a_dead_worker_doesnt_write_onto_a_retasked_claim(self):
        new = dict(self.claim(), task="p-2", token="token-of-p-2")

        def swapped_during(answer):
            def look(name, meta):
                self.ra.write_claim(self.d, new)
                return answer
            return look

        for answer, seen in (("dead", None), ("alive", 1)):
            self.ra.write_claim(self.d, dict(new, task="p-1", token="token-one", dead_seen=seen))
            with mock.patch.object(self.ra, "worker_liveness", swapped_during(answer)):
                self.ra.muster_release_dead(NAME, self.d, "a test")
            self.assertEqual(self.claim(), new, answer)

    def test_the_command_line(self):
        with mock.patch.object(self.ra, "cmd_retask") as cmd, \
                mock.patch.object(sys, "argv", ["rex-agent", "retask", NAME, "p-2", "-",
                                                "--release", "--lease", "2h"]):
            self.ra.main()
        a = cmd.call_args[0][0]
        self.assertEqual((a.name, a.task_id, a.brief, a.release, a.lease),
                         (NAME, "p-2", "-", True, "2h"))


class EnvTest(Base):
    def shell(self, env_file):
        """MUSTER_TASK in a shell command run as Claude Code runs one: after CLAUDE_ENV_FILE."""
        with open(env_file) as f:
            script = f.read() + 'printf %s "$MUSTER_TASK"'
        return subprocess.run(["/bin/sh", "-c", script], env={"MUSTER_TASK": "p-1"},
                              capture_output=True, text=True, check=True).stdout

    def test_a_claude_workers_commands_read_the_claim_as_it_is_now(self):
        env_file = os.path.join(self.tmp.name, "session env.sh")
        os.environ["CLAUDE_ENV_FILE"] = env_file
        self.hook("session-start", source="startup")
        self.hook("session-start", source="compact")
        with open(env_file) as f:
            self.assertEqual(f.read(), self.ra.env_line(self.d), "written once")
        self.assertEqual(self.shell(env_file), "p-1")
        self.muster.close("p-1")
        self.assertEqual(self.retask()[1], 0)
        self.assertEqual(self.shell(env_file), "p-2")

    def test_the_hooks_see_the_claim_as_it_is_now(self):
        self.muster.close("p-1")
        self.assertEqual(self.retask()[1], 0)
        os.environ.update(MUSTER_TASK="p-1", MUSTER_TOKEN="token-one")  # as launched
        self.hook("notify")
        self.assertEqual((os.environ["MUSTER_TASK"], os.environ["MUSTER_TOKEN"]),
                         ("p-2", "token-of-p-2"))


class PlainCommandTest(Base):
    """`rex-agent muster`, what a worker with an older claim in its environment runs instead."""

    def run_muster(self, *args, **env):
        ran = []
        environ = dict({"REX_AGENT_RUN": self.d, "MUSTER_TASK": "p-1",
                        "MUSTER_TOKEN": "token-one"}, **env)
        with mock.patch.dict(os.environ, environ), \
                mock.patch.object(self.ra.os, "execvpe", lambda *a: ran.append(a)), \
                mock.patch.object(sys, "argv", ["rex-agent", "muster"] + list(args)), \
                contextlib.redirect_stderr(io.StringIO()):
            try:
                self.ra.main()
            except SystemExit as e:
                return e.code, ran
        return 0, ran

    def test_it_runs_muster_with_the_claim_held_now(self):
        self.muster.close("p-1")
        self.assertEqual(self.retask()[1], 0)
        code, [(program, argv, env)] = self.run_muster("--json", "show", "p-2", "--events")
        self.assertEqual((code, program), (0, "/bin/muster"))
        self.assertEqual(argv, ["/bin/muster", "--json", "show", "p-2", "--events"])
        self.assertEqual((env["MUSTER_AGENT"], env["MUSTER_TASK"], env["MUSTER_TOKEN"],
                          env["MUSTER_RUN"]), (NAME, "p-2", "token-of-p-2", NAME))

    def test_it_runs_no_program_and_takes_no_force(self):
        for args in (("run", "p-1", "--", "sh"), ("close", "p-1", "--force"), ("export",), ()):
            code, ran = self.run_muster(*args)
            self.assertEqual((code, ran), (1, []), args)
        self.assertEqual(self.run_muster("show", "p-1", REX_AGENT_RUN="")[0], 1)

    def test_an_agy_worker_runs_it_without_a_prompt_and_the_guard_reads_it(self):
        self.assertIn("rex-agent muster step", self.ra.AGY_ALLOWED_COMMANDS)
        self.assertIsNotNone(self.ra.guard_reason("rex-agent muster close p-1 --force", "/"))


class CodexRetaskTest(Base):
    agent = "codex"

    def setUp(self):
        super().setUp()
        self.turns, self.down = [], False  # the worker's thread on the daemon, newest first
        test, ra = self, self.ra

        class Daemon:
            def __init__(self, **kw):
                if test.down:
                    raise ra.CodexError("no answer")

            def result(self, method, params):
                return {"data": [{"id": i, "status": s} for i, s in test.turns]}

            def close(self):
                pass

        patch = mock.patch.object(ra, "Codex", Daemon)
        patch.start()
        self.addCleanup(patch.stop)

    def thread(self, *turns):
        """The worker's recorded thread, holding TURNS, (id, status) newest first."""
        self.turns = turns
        self.meta["codex_thread"] = "th"
        self.ra.write_json(os.path.join(self.d, "meta.json"), self.meta)

    def test_a_codex_worker_gets_its_config_rewritten_and_is_told_to_source_the_claim(self):
        repo, wt = self.worktree()
        self.meta.update(worktree=wt, repo=repo, launch=["env", "/bin/codex", "-C", wt])
        self.ra.write_json(os.path.join(self.d, "meta.json"), self.meta)
        with contextlib.redirect_stderr(io.StringIO()):
            self.ra.codex_extra_roots(self.d, self.meta, ["-C", wt])
        self.assertIn("token-one", self.config(wt))
        self.muster.close("p-1")
        self.assertEqual(self.retask()[1], 0)
        self.assertIn("token-of-p-2", self.config(wt))
        self.assertNotIn("token-one", self.config(wt))
        self.assertIn("so write each `muster` command as `rex-agent muster`", self.sent[0])
        self.assertNotIn("&&", self.sent[0])

    def test_one_that_cant_run_muster_is_refused_a_runs_audit(self):
        self.meta["muster_fallback"] = "your sandbox is read-only"
        self.ra.write_json(os.path.join(self.d, "meta.json"), self.meta)
        self.muster.close("p-1")
        with mock.patch.object(self.ra, "muster_task", lambda *a: {"serves": {"task": "p-0"}}):
            _, code, err = self.retask()
        self.assertEqual(code, 1)
        self.assertIn("read-only", err)
        self.assertNotIn("claim", self.muster.verbs())

    def test_the_done_of_a_turn_under_way_doesnt_close_the_new_task(self):
        self.meta["muster_fallback"] = "your sandbox is read-only"
        self.ra.write_json(os.path.join(self.d, "meta.json"), self.meta)
        self.ra.set_status(self.d, "working")  # still on p-1's last turn
        self.muster.close("p-1")
        ends = lambda *a: self.ra.codex_turn_muster(self.d, "completed", "DONE\n\np-1 is finished.")
        with mock.patch.object(self.ra, "muster_notices_setup", ends):  # the turn ends meanwhile
            _, code, err = self.retask()
        self.assertNotIn(("close", "p-2"), [c[:2] for c in self.muster.calls])
        self.assertEqual(code, 1)
        self.assertIn("turn", err)

    def end(self, turn, text):
        self.ra.finish_codex_turn(
            self.d, self.meta, {"thread": "th"}, os.path.join(self.d, "codex.json"),
            {"id": turn, "status": "completed", "items": [{"type": "agentMessage", "text": text}]})

    def acted_on(self, task):
        return [c[0] for c in self.muster.calls
                if c[1] == task and c[0] in ("close", "block", "note")]

    def working_on_p1(self):
        self.muster.__init__()
        self.ra.write_claim(self.d, dict(self.claim(), task="p-1", token="token-one", ended=None))
        self.muster.close("p-1")
        self.ra.set_status(self.d, "working")

    def test_a_retask_while_an_ended_turn_is_acted_on_leaves_the_new_task_alone(self):
        """The status says `done` before the turn's DONE or BLOCKED is acted on, so a retask
        after a `wait` can land between the two."""
        for n, text in enumerate(("DONE\n\np-1 is finished.", "BLOCKED: no key")):
            with self.subTest(text):
                self.working_on_p1()
                got = []
                self.muster.during = lambda: got.append(self.retask()[1])  # as the turn end renews
                with self.no_lock():
                    self.end("u%d" % n, text)
                self.assertEqual((got, self.acted_on("p-2")), ([0], []))
                self.assertEqual(self.claim()["task"], "p-2")
                self.assertIsNone(self.claim().get("ended"))
                self.assertIn("a retask has taken it off since", self.told[-1])

    def test_a_retask_waits_for_the_end_of_a_turn(self):
        self.working_on_p1()

        def act(during):
            self.muster.during = during
            self.end("u1", "DONE\n\np-1 is finished.")

        self.assertEqual(self.refused_meanwhile(act), [3])
        self.assertEqual((self.claim()["task"], self.acted_on("p-2")), ("p-1", []))
        self.assertEqual(self.retask()[1], 0, "once the turn's end is done with")

    def test_a_worker_with_no_task_at_the_turns_end_has_none_to_close(self):
        os.remove(os.path.join(self.d, "muster.json"))
        self.ra.set_status(self.d, "working")
        real, got = self.ra.set_status, []

        def done_then_retask(d, state, **kw):
            st = real(d, state, **kw)
            if state == "done" and not got:
                got.append(None)
                got[0] = self.retask()[1]
            return st

        with self.no_lock(), mock.patch.object(self.ra, "set_status", done_then_retask):
            self.end("u1", "DONE\n\nthe brief is done.")
        self.assertEqual((got, self.acted_on("p-2")), ([0], []))

    def test_a_turn_the_watcher_hasnt_seen_refuses_the_retask(self):
        self.muster.close("p-1")  # the status says done: the watcher lags
        self.thread(("u2", "inProgress"), ("u1", "completed"))
        _, code, err = self.retask()
        self.assertEqual((code, self.muster.calls), (1, []), err)
        self.down = True
        _, code, err = self.retask()
        self.assertEqual((code, self.muster.calls), (6, []), err)

    def test_a_turn_that_begins_on_the_daemon_while_muster_is_asked_stops_the_swap(self):
        self.muster.close("p-1")
        self.thread(("u1", "completed"))

        def brief(*a):
            self.turns = (("u2", "inProgress"), ("u1", "completed"))
            return "# brief\n"

        with mock.patch.object(self.ra, "muster_brief", brief):
            _, code, err = self.retask()
        self.assertEqual((code, self.claim()["task"]), (1, "p-1"), err)
        self.assertEqual(self.muster.tasks["p-2"]["status"], "open")

    def test_a_turn_that_ended_before_the_retask_and_is_read_after_it_does_nothing(self):
        self.muster.close("p-1")
        self.thread(("u1", "completed"))
        self.assertEqual(self.retask()[1], 0)
        self.end("u1", "DONE\n\np-1 is finished.")  # the watcher caught up only now
        self.assertEqual(self.acted_on("p-2"), [])
        self.assertIn("about Muster task p-1, which a retask has taken it off", self.told[-1])
        self.end("u2", "DONE\n\np-2 is finished.")  # the new task's own turn
        self.assertEqual(self.acted_on("p-2"), ["close"])


class AgyRetaskTest(Base):
    agent = "agy"

    def stop(self, during):
        with mock.patch.object(self.ra, "agy_last_reply", lambda t: "p-1's report"), \
                mock.patch.object(self.ra, "push_to_orchestrator", during):
            self.hook("agy-stop")

    def test_a_report_isnt_noted_on_the_task_of_a_retask_that_its_push_let_in(self):
        self.muster.close("p-1")
        self.ra.set_status(self.d, "working")
        got = []
        with self.no_lock():
            self.stop(lambda *a: got.append(self.retask()[1]))
        self.assertEqual(got, [0])
        self.assertNotIn(("note", "p-2"), [c[:2] for c in self.muster.calls])

    def test_a_retask_waits_for_the_report_to_be_noted(self):
        self.ra.set_status(self.d, "working")
        self.assertEqual(self.refused_meanwhile(self.stop), [3])
        self.assertIn(("note", "p-1"), [c[:2] for c in self.muster.calls])


class ClaudeTurnEndTest(Base):
    def stop(self, during):
        """The Stop hook, with DURING run as its report's renewal is out."""
        self.muster.during = during
        self.hook("stop", last_assistant_message="p-1's report")

    def test_a_report_isnt_noted_on_the_task_of_a_retask_made_meanwhile(self):
        self.ra.set_status(self.d, "working")
        got = []
        with self.no_lock():
            self.stop(lambda: got.append(self.retask(release=True)[1]))
        self.assertEqual(got, [0])
        self.assertEqual([c[:2] for c in self.muster.calls if c[0] == "note"], [])

    def test_a_retask_waits_for_the_report_to_be_noted(self):
        self.ra.set_status(self.d, "working")
        self.assertEqual(self.refused_meanwhile(self.stop), [3])
        self.assertIn(("note", "p-1"), [c[:2] for c in self.muster.calls])


class NoLongerYoursTest(Base):
    TAKEN = "p-1: the claim was taken back"

    def test_a_task_closed_as_done_tells_nobody(self):
        self.muster.close("p-1")
        self.assertEqual(self.ra.muster_renew(self.d, "keeper"), 4)
        self.assertEqual(self.claim()["ended"]["how"], "closed")
        self.assertEqual(self.told, [])
        self.assertEqual(self.ra.lost_notice(self.d), "")
        self.assertEqual(self.ra.task_column(self.d), "p-1 closed")

    def test_its_taken_back_notice_doesnt_wake_the_worker_pushed_or_fetched(self):
        self.muster.close("p-1")
        note = self.push(7, self.TAKEN)
        self.assertEqual(self.sent, [])
        self.assertIn("not delivered", note)
        self.muster.inbox = [self.notice(8, "taken_back"), self.notice(9, "note_added")]
        self.assertEqual(self.ra.muster_inbox(self.d, "prompt"), ["#9 note_added p-1: note_added"])
        self.assertEqual(self.hook("prompt").strip(), "")
        self.assertEqual(self.told, [])

    def test_a_task_another_agent_took_over_and_finished_is_a_loss(self):
        self.muster.close("p-1")
        self.muster.tasks["p-1"]["claimers"] = [NAME, "another"]
        self.assertEqual(self.ra.muster_renew(self.d, "keeper"), 4)
        self.assertEqual(self.claim()["ended"]["how"], "lost")
        self.assertEqual(len(self.told), 1)
        self.push(7, self.TAKEN)
        self.assertIn("Stop working on it", self.sent[0])

    def test_an_expired_notice_doesnt_hide_the_loss_after_the_claim_is_revived(self):
        for way in ("push", "inbox"):
            with self.subTest(way):
                self.ra.set_told_lost(self.d, "p-1", False)
                self.ra.update_claim(self.d, ended=None)
                self.muster.tasks["p-1"] = Muster.task("in_progress", NAME, "token-one")
                self.muster.down = {"renew"}  # musterd gives no answer just then
                if way == "push":
                    self.push(7, "p-1: the claim expired")
                    self.assertIn("the claim expired", self.sent[-1])
                else:
                    self.muster.inbox = [self.notice(8, "expired")]
                    self.assertIn("#8", self.hook("prompt"))
                self.muster.down = set()
                self.assertEqual(self.ra.muster_renew(self.d, "keeper"), 0)  # revived
                self.muster.block("p-1")  # and taken back later
                self.assertIn("no longer hold task p-1", self.hook("prompt"))

    def test_a_task_closed_otherwise_is_news(self):
        self.muster.close("p-1", "wontfix")
        self.push(7, self.TAKEN)
        self.assertIn("Stop working on it", self.sent[0])
        self.assertEqual(len(self.told), 1)

    def test_a_task_taken_back_is_said_once(self):
        self.muster.block("p-1")
        self.push(7, self.TAKEN)
        [said] = self.sent
        self.assertIn("[muster #7] " + self.TAKEN, said)
        self.assertIn("Stop working on it", said)
        self.push(11, self.TAKEN)
        self.push(12, "p-1: the claim expired")
        self.assertEqual(len(self.sent), 1)
        self.muster.inbox = [self.notice(13, "taken_back")]
        self.assertEqual(self.hook("prompt").strip(), "")
        self.assertEqual(len(self.told), 1)

    def test_a_prompt_says_it_once_with_the_inbox_and_not_at_the_next(self):
        self.muster.block("p-1")
        self.muster.inbox = [self.notice(13, "taken_back")]
        first = self.hook("prompt")
        self.assertEqual(first.count("no longer hold task p-1"), 1)
        self.assertNotIn("#13", first)
        self.assertEqual(self.hook("prompt").strip(), "")
        self.push(14, self.TAKEN)
        self.assertEqual(self.sent, [])

    def test_a_push_that_fails_is_still_to_be_said(self):
        self.muster.block("p-1")
        self.undeliverable = True
        with self.assertRaises(self.ra.DeliverError):
            self.push(7, self.TAKEN)
        self.assertIn("Stop working on it", self.ra.lost_notice(self.d))

    def test_the_task_a_retask_took_the_worker_off_says_nothing_more(self):
        self.assertEqual(self.retask(release=True)[1], 0)
        self.sent.clear()
        self.push(7, self.TAKEN)
        self.muster.inbox = [self.notice(8, "taken_back"), self.notice(9, "expired")]
        self.assertEqual(self.ra.muster_inbox(self.d, "prompt"), [])
        self.assertEqual(self.sent, [])
        # Given the task again, its loss is news again.
        self.ra.set_status(self.d, "done")  # the turn the retask started has ended
        self.muster.close("p-2")
        self.assertEqual(self.retask("p-1")[1], 0)
        self.muster.block("p-1")
        self.assertEqual(self.hook("prompt").count("no longer hold task p-1"), 1)

    def test_another_task_the_worker_claimed_itself_is_judged_by_its_own_state(self):
        self.muster.close("p-2")
        self.push(7, "p-2: the claim was taken back")
        self.assertEqual(self.sent, [])
        self.muster.block("p-2")
        self.ra.set_told_lost(self.d, "p-2", False)
        self.push(8, "p-2: the claim was taken back")
        self.push(9, "p-2: the claim was taken back")
        self.assertEqual(self.sent, ["[muster #8] p-2: the claim was taken back"])
        self.assertEqual(self.claim()["task"], "p-1")

    def test_close_says_a_finished_task_is_already_closed(self):
        self.muster.close("p-1")
        said = self.ra.muster_give_back(self.d, "release")
        self.assertEqual(said, "Muster task p-1 is already closed: left as it is")


if __name__ == "__main__":
    unittest.main()
